//! Logs meals from photos and typed messages sent to a Telegram bot. The app asks Telegram for messages, so no port is open to it.

use base64::{Engine, prelude::BASE64_STANDARD};

use super::*;

const HELP: &str = "Send a photo of your meal or its nutrition label (as a photo, not a file). \
A caption such as \"ate half\" helps the estimate.\n\nNo photo? Type what you had, such as \"2 slices of toast for breakfast\". For another day, say so: \"1 Yakult for yesterday's snack\".\n\nUnder each meal, tap Breakdown for the calories of each part, or Edit to correct it.";
const EDIT_HELP: &str = "What should I change? Just type it, for example:\n\nI only ate half\nI also had a fried egg\nIt was duck, not chicken\nIt's 650 calories";

pub struct Bot {
    app: Arc<App>,
    url: String,
    token: String,
    owner: Option<i64>,
    agent: ureq::Agent,
}

/// Names a message for good. IDs alone restart from 1 if the user switches to another bot.
fn key(message: &Value) -> String {
    format!("{}-{}", message["date"], message["message_id"])
}

fn text_of(e: rusqlite::Error) -> String {
    Error::from(e).1
}

fn linked_meal(db: &Connection, key: &str) -> Result<Option<Meal>, String> {
    db.query_row("SELECT meals.* FROM meals JOIN telegram ON meal = id WHERE message = ?", [key], read_meal)
        .optional()
        .map_err(text_of)
}

fn link(db: &Connection, key: &str, meal: i64) -> Result<(), String> {
    db.execute("INSERT OR REPLACE INTO telegram (message, meal) VALUES (?, ?)", params![key, meal])
        .map(|_| ())
        .map_err(text_of)
}

/// Lists the day a message was sent and the week before it, in Singapore time.
fn recent_days(db: &Connection, sent: &Value) -> Result<String, String> {
    let day = |ago: i64| {
        let (date, weekday): (String, u16) = db.query_row(
            "SELECT date(?1, 'unixepoch', '+8 hours', ?2), CAST(strftime('%w', ?1, 'unixepoch', '+8 hours', ?2) AS INTEGER)",
            params![sent.as_i64(), format!("-{ago} days")],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let name = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"][usize::from(weekday)];
        let when = ["today, ", "yesterday, "].get(ago as usize).unwrap_or(&"");
        Ok(format!("{when}{name} {date}"))
    };
    Ok((0..=7).map(day).collect::<rusqlite::Result<Vec<_>>>().map_err(text_of)?.join("; "))
}

fn summary(db: &Connection, m: &Meal) -> Result<String, String> {
    let total: f64 = db.query_row("SELECT sum(kcal) FROM meals WHERE day = ?", [&m.day], |r| r.get(0)).map_err(text_of)?;
    let goal = daily_goal(db).map_err(text_of)?.map(|(goal, _)| format!(" of {goal:.0}")).unwrap_or_default();
    let portion = if m.portion.is_empty() { String::new() } else { format!(", {}", m.portion) };
    Ok(format!(
        "{}{portion}\n{:.0} kcal\nProtein {:.0} g, carbs {:.0} g, fat {:.0} g\n\nSaved as {} on {}.\nDay total: {total:.0}{goal} kcal",
        m.food, m.kcal, m.protein, m.carbs, m.fat, m.category, m.day
    ))
}

fn breakdown(items: &[Item]) -> String {
    let lines = items.iter().map(|i| {
        let amount = if i.amount.is_empty() { String::new() } else { format!(", {}", i.amount) };
        format!("\n• {}{amount}: {:.0} kcal", i.name, i.kcal)
    });
    format!("\n\nBreakdown{}", lines.collect::<String>())
}

/// `parts` is the button that shows or hides the breakdown.
fn keyboard(category: &str, parts: &str) -> Value {
    let button = |data: &str| {
        let text = if data == category { format!("✓ {data}") } else { data.into() };
        json!({ "text": text, "callback_data": data })
    };
    json!({ "inline_keyboard": [
        [button("Breakfast"), button("Lunch")],
        [button("Dinner"), button("Snack")],
        [button(parts)],
        [button("Edit"), button("Delete")]
    ]})
}

impl Bot {
    pub fn new(app: Arc<App>) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(70)))
            .http_status_as_error(false)
            .build()
            .into();
        Bot { url: app.telegram_url.clone(), app, token: String::new(), owner: None, agent }
    }

    /// Asks Telegram whether a token works.
    pub fn check(mut self, token: String) -> Result<(), String> {
        self.token = token;
        self.call("getMe", json!({})).map(|_| ())
    }

    pub fn run(mut self) {
        let mut next = 0;
        loop {
            let now = self.app.settings();
            if now.telegram_token != self.token {
                (self.token, next) = (now.telegram_token, 0); // each bot numbers its own messages
            }
            if self.token.is_empty() {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            // Waits up to 50 seconds for a message. Asking from `next` also tells Telegram the earlier ones are done.
            match self.call("getUpdates", json!({ "offset": next, "timeout": 50, "allowed_updates": ["message", "callback_query"] })) {
                Ok(updates) => {
                    let now = self.app.settings();
                    if now.telegram_token != self.token {
                        continue; // the settings changed during the wait
                    }
                    self.owner = now.telegram_user;
                    for update in updates.as_array().into_iter().flatten() {
                        next = update["update_id"].as_i64().unwrap_or(next) + 1;
                        self.handle(update);
                    }
                }
                Err(e) => {
                    eprintln!("Telegram: {e}");
                    std::thread::sleep(Duration::from_secs(10));
                }
            }
        }
    }

    /// Error text for the log and the chat. The token is part of every address, so it must never show.
    fn explain(&self, e: ureq::Error) -> String {
        format!("Couldn't reach Telegram: {e}").replace(&self.token, "(token)")
    }

    fn call(&self, method: &str, body: Value) -> Result<Value, String> {
        let mut reply: Value = self
            .agent
            .post(format!("{}/bot{}/{method}", self.url, self.token))
            .send_json(body)
            .and_then(|mut r| r.body_mut().read_json())
            .map_err(|e| self.explain(e))?;
        if reply["ok"] == true { Ok(reply["result"].take()) } else { Err(format!("{method} failed: {}", reply["description"])) }
    }

    fn say(&self, text: &str) -> Result<Value, String> {
        self.call("sendMessage", json!({ "chat_id": self.owner, "text": text }))
    }

    fn download(&self, photo: &Value) -> Result<String, String> {
        let file = self.call("getFile", json!({ "file_id": photo["file_id"] }))?;
        let path = file["file_path"].as_str().unwrap_or_default();
        let bytes = self
            .agent
            .get(format!("{}/file/bot{}/{path}", self.url, self.token))
            .call()
            .and_then(|mut r| r.body_mut().read_to_vec())
            .map_err(|e| self.explain(e))?;
        if !bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            return Err("Telegram didn't return the photo. Try sending it again.".into());
        }
        Ok(format!("{JPEG}{}", BASE64_STANDARD.encode(bytes)))
    }

    fn handle(&self, update: &Value) {
        let (tap, message) = (&update["callback_query"], &update["message"]);
        let (from, chat) = if tap.is_object() { (&tap["from"], &tap["message"]["chat"]) } else { (&message["from"], &message["chat"]) };
        let Some(owner) = self.owner else {
            println!("Telegram message from {}, ID {}. If that's you, enter that ID in the app's Settings.", from["first_name"], from["id"]);
            return;
        };
        // A private chat has the same ID as its user, so this also ignores groups.
        if from["id"] != owner || chat["id"] != owner {
            return;
        }
        let done = if tap.is_object() { self.tapped(tap) } else { self.received(message) };
        if let Err(e) = done {
            eprintln!("Telegram: {e}");
            let _ = self.say(&e);
        }
    }

    fn received(&self, message: &Value) -> Result<(), String> {
        if let Some(sizes) = message["photo"].as_array() {
            return self.log_photo(message, sizes);
        }
        let (meal, items, repeated) = {
            let db = self.app.db.blocking_lock();
            let meal = linked_meal(&db, &key(&message["reply_to_message"]))?;
            let items = meal.as_ref().map(|m| read_items(&db, m.id)).transpose().map_err(text_of)?.unwrap_or_default();
            (meal, items, linked_meal(&db, &key(message))?.is_some())
        };
        let Some(words) = message["text"].as_str().filter(|t| !t.starts_with('/')) else {
            return self.say(HELP).map(|_| ());
        };
        if repeated {
            return Ok(()); // Telegram sent it twice; a second egg would be wrong
        }
        let Some(mut meal) = meal else {
            if message["reply_to_message"].is_object() {
                return Err("I can't find the meal you replied to. To log something new, type it without replying.".into());
            }
            return self.log_text(message, words);
        };
        self.typing();
        let Some(new) = ask_ai_to_edit(&self.app, &meal, &items, words)? else {
            return Err("I didn't find a change to the food, amount or numbers in that, so nothing changed. For the meal type, use the buttons. For the day, use the web page.".into());
        };
        (meal.food, meal.portion, meal.kcal) = (new.food, new.portion, new.kcal);
        (meal.protein, meal.carbs, meal.fat) = (new.protein, new.carbs, new.fat);
        {
            let mut db = self.app.db.blocking_lock();
            let both = db.transaction().map_err(text_of)?;
            update_meal(&both, meal.id, &meal).map_err(text_of)?;
            save_items(&both, meal.id, &new.items).map_err(text_of)?;
            link(&both, &key(message), meal.id)?;
            both.commit().map_err(text_of)?;
        }
        self.show(&meal, &format!("\n\n{}", new.assumptions))
    }

    fn typing(&self) {
        let _ = self.call("sendChatAction", json!({ "chat_id": self.owner, "action": "typing" }));
    }

    fn log_photo(&self, message: &Value, sizes: &[Value]) -> Result<(), String> {
        // Telegram sends an album as one message per photo. They share this ID.
        let album = message["media_group_id"].as_str().map(|id| format!("album-{id}"));
        {
            let db = self.app.db.blocking_lock();
            if linked_meal(&db, &key(message))?.is_some() {
                return Ok(()); // Telegram repeats a message if the app stopped before confirming it
            }
            if let Some(album) = &album && linked_meal(&db, album)?.is_some() {
                return Ok(()); // already logged from an earlier photo
            }
        }
        self.typing();
        // Telegram offers each photo in several sizes, smallest first.
        let size = |limit: i64| {
            let fits = |p: &&Value| p["width"].as_i64().max(p["height"].as_i64()) <= Some(limit);
            sizes.iter().rfind(fits).or(sizes.first()).unwrap_or(&Value::Null)
        };
        let scan = Scan { photo: self.download(size(1280))?, note: message["caption"].as_str().unwrap_or_default().into(), days: self.days(message)? };
        let found = ask_ai(&self.app, &scan)?;
        // The meal is paid for by now, so a failed download falls back to the large photo.
        let small = size(400);
        let photo = self.download(small).or_else(|_| self.download(small)).unwrap_or(scan.photo);

        let once = if album.is_some() { "\n\nAn album counts as one meal, from one photo. Send different meals separately." } else { "" };
        self.log(message, found, photo, album.as_deref(), once)
    }

    fn log_text(&self, message: &Value, words: &str) -> Result<(), String> {
        self.typing();
        let found = ask_ai(&self.app, &Scan { photo: String::new(), note: words.into(), days: self.days(message)? })?;
        self.log(message, found, String::new(), None, "")
    }

    fn days(&self, message: &Value) -> Result<String, String> {
        recent_days(&self.app.db.blocking_lock(), &message["date"])
    }

    /// Saves a new meal and shows it.
    fn log(&self, message: &Value, found: Estimate, photo: String, album: Option<&str>, extra: &str) -> Result<(), String> {
        let about = format!("\n\nLikely {:.0} to {:.0} kcal. {}{extra}", found.kcal_low, found.kcal_high, found.assumptions);
        let meal = {
            let mut db = self.app.db.blocking_lock();
            // Singapore time, from when the message was sent.
            let (day, time): (String, String) = db
                .query_row(
                    "SELECT date(?1, 'unixepoch', '+8 hours'), strftime('%H:%M', ?1, 'unixepoch', '+8 hours')",
                    [message["date"].as_i64()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(text_of)?;
            // A wrong day would go unnoticed, so an odd one is refused instead of becoming today.
            let named = found.eaten_on.trim();
            let past = || db.query_row("SELECT date(?1) IS ?1 AND ?1 <= ?2", [named, &day], |r| r.get::<_, bool>(0)).map_err(text_of);
            if !named.is_empty() && !past()? {
                return Err("I couldn't match that to today or an earlier day, so nothing was logged. Send it again with a day such as \"yesterday\" or \"27 December\".".into());
            }
            let day = if named.is_empty() { day } else { named.into() };
            let said = ["Breakfast", "Lunch", "Dinner", "Snack"].into_iter().find(|m| m.eq_ignore_ascii_case(found.meal.trim()));
            let category = said.unwrap_or(meal_at(&meal_times(&db).map_err(text_of)?, &time));
            let mut meal = Meal {
                id: 0,
                day,
                category: category.into(),
                food: found.food,
                portion: found.portion,
                kcal: found.kcal,
                protein: found.protein,
                carbs: found.carbs,
                fat: found.fat,
                photo,
                items: found.items,
            };
            let both = db.transaction().map_err(text_of)?;
            meal.id = insert_meal(&both, &meal).map_err(text_of)?;
            link(&both, &key(message), meal.id)?;
            if let Some(album) = album {
                link(&both, album, meal.id)?;
            }
            both.commit().map_err(text_of)?;
            meal
        };
        self.show(&meal, &about)
    }

    fn show(&self, meal: &Meal, extra: &str) -> Result<(), String> {
        let text = summary(&self.app.db.blocking_lock(), meal)? + extra;
        let sent = self.call("sendMessage", json!({ "chat_id": self.owner, "text": text, "reply_markup": keyboard(&meal.category, "Breakdown") }))?;
        link(&self.app.db.blocking_lock(), &key(&sent), meal.id)
    }

    fn tapped(&self, tap: &Value) -> Result<(), String> {
        let _ = self.call("answerCallbackQuery", json!({ "callback_query_id": tap["id"] })); // stops the button's spinner
        let (message, choice) = (&tap["message"], tap["data"].as_str().unwrap_or_default());
        let Some(mut meal) = linked_meal(&self.app.db.blocking_lock(), &key(message))? else {
            return Err("I can't find that meal. It may have been deleted, or the message is too old. Try the web app.".into());
        };
        let change = |method: &str, text: Option<String>, markup: Value| {
            let mut body = json!({ "chat_id": self.owner, "message_id": message["message_id"], "reply_markup": markup });
            if let Some(text) = text {
                body["text"] = text.into();
            }
            match self.call(method, body) {
                Err(e) if !e.contains("message is not modified") => Err(e), // a double tap changes nothing
                _ => Ok(()),
            }
        };
        match choice {
            "Edit" => {
                let sent = self.call("sendMessage", json!({ "chat_id": self.owner, "text": EDIT_HELP, "reply_markup": { "force_reply": true } }))?;
                link(&self.app.db.blocking_lock(), &key(&sent), meal.id)
            }
            "Delete" => change("editMessageReplyMarkup", None, json!({ "inline_keyboard": [[
                { "text": "Yes, delete it", "callback_data": "Yes" }, { "text": "Keep it", "callback_data": "Keep" }
            ]]})),
            "Keep" => change("editMessageReplyMarkup", None, keyboard(&meal.category, "Breakdown")),
            "Yes" => {
                self.app.db.blocking_lock().execute("DELETE FROM meals WHERE id = ?", [meal.id]).map_err(text_of)?;
                change("editMessageText", Some(format!("Deleted: {}, {:.0} kcal", meal.food, meal.kcal)), json!({ "inline_keyboard": [] }))
            }
            "Breakdown" | "Hide breakdown" => {
                let (items, text) = {
                    let db = self.app.db.blocking_lock();
                    (read_items(&db, meal.id).map_err(text_of)?, summary(&db, &meal)?)
                };
                if choice == "Hide breakdown" {
                    return change("editMessageText", Some(text), keyboard(&meal.category, "Breakdown"));
                }
                if items.is_empty() {
                    return Err("There's no breakdown for this meal. Meals logged before this feature, or changed on the web page, don't have one. \
                        To get one, tap Edit and type what's in it.".into());
                }
                change("editMessageText", Some(text + &breakdown(&items)), keyboard(&meal.category, "Hide breakdown"))
            }
            same if same == meal.category => Ok(()),
            category => {
                meal.category = category.into();
                let text = {
                    let db = self.app.db.blocking_lock();
                    update_meal(&db, meal.id, &meal).map_err(text_of)?;
                    summary(&db, &meal)?
                };
                change("editMessageText", Some(text), keyboard(category, "Breakdown"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as Sync;

    #[tokio::test(flavor = "multi_thread")]
    async fn logs_edits_and_deletes_a_meal_for_its_owner_only() {
        // One stand-in server for both Telegram and the AI. It keeps what the bot sent.
        type Sent = Arc<Sync<Vec<(String, Value)>>>;
        async fn telegram(State(sent): State<Sent>, Path(method): Path<String>, Json(body): Json<Value>) -> Json<Value> {
            let mut sent = sent.lock().unwrap();
            sent.push((method.clone(), body.clone()));
            let result = match method.as_str() {
                "getFile" => json!({ "file_path": body["file_id"] }),
                _ => json!({ "message_id": 100 + sent.len(), "date": 5 }),
            };
            Json(json!({ "ok": true, "result": result }))
        }
        async fn ai(Json(body): Json<Value>) -> Json<Value> {
            let content = &body["messages"][0]["content"];
            if let Some(typed) = content.as_str().and_then(|c| c.strip_prefix("The user typed: ")) {
                assert!(body["system"].as_str().unwrap().contains("There is no photo"));
                assert!(body["system"].as_str().unwrap().contains("Recent days: today, Wednesday 2026-12-23; yesterday, Tuesday 2026-12-22; Monday 2026-12-21;"));
                let (food, meal, eaten_on) = match typed {
                    "2 slices of bread for breakfast" => ("Bread", "Breakfast", ""),
                    "2 slices of bread" => ("Bread", "", ""),
                    "1 Yakult for yesterday's snack" => ("Yakult", "Snack", "2026-12-22"),
                    "lunch on 27 November" => ("Rice", "Lunch", "2026-11-27"),
                    "dinner tomorrow" => ("Rice", "Dinner", "2026-12-24"),
                    "30 February" => ("Rice", "Dinner", "2026-02-30"),
                    "some day" => ("Rice", "Dinner", "someday"),
                    _ => ("", "", ""),
                };
                let found = json!({ "food": food, "portion": "2 slices", "kcal": 160, "kcal_low": 140, "kcal_high": 180, "protein": 5, "carbs": 30, "fat": 2,
                    "matched": "", "assumptions": "Plain white bread", "meal": meal, "eaten_on": eaten_on, "items": [{ "name": "Bread", "amount": "2 slices", "kcal": 160 }] });
                return Json(json!({ "content": [{ "type": "text", "text": found.to_string() }] }));
            }
            if let Some(edit) = content.as_str() {
                let (saved, words) = edit.split_once("\nThe user says: ").unwrap();
                let mut meal: Value = serde_json::from_str(saved.trim_start_matches("Saved meal: ")).unwrap();
                match words {
                    "I also had an egg" => {
                        (meal["kcal"], meal["portion"]) = (json!(meal["kcal"].as_f64().unwrap() + 90.0), "1 bowl and an egg".into());
                        meal["items"].as_array_mut().unwrap().push(json!({ "name": "Egg", "amount": "1", "kcal": 90 }));
                    }
                    "it's 99999" => meal["kcal"] = json!(99999),
                    _ => meal["food"] = "".into(),
                }
                meal.as_object_mut().unwrap().extend(json!({ "kcal_low": 0, "kcal_high": 0, "matched": "", "assumptions": "Added an egg" }).as_object().unwrap().clone());
                return Json(json!({ "content": [{ "type": "text", "text": meal.to_string() }] }));
            }
            assert_eq!(content[1]["text"], "Note from the user: ate half");
            assert_eq!(content[0]["source"]["data"], BASE64_STANDARD.encode(b"\xff\xd8\xffbig"), "the AI gets the large size");
            let found = r#"{"food":"Laksa","portion":"1 bowl","kcal":590,"kcal_low":450,"kcal_high":637,"protein":17,"carbs":58,"fat":32,"matched":"","assumptions":"Prawns","items":[{"name":"Noodles in gravy","amount":"1 bowl","kcal":540},{"name":"Prawns","amount":"3","kcal":50}]}"#;
            Json(json!({ "content": [{ "type": "text", "text": found }] }))
        }
        let sent = Sent::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .route("/ai", post(ai))
            .route("/botTOKEN/{method}", post(telegram))
            .route("/file/botTOKEN/{name}", get(|Path(name): Path<String>| async move { [if name == "broken" { b"".as_slice() } else { b"\xff\xd8\xff" }, name.as_bytes()].concat() }))
            .with_state(sent.clone());
        tokio::spawn(async { axum::serve(listener, router).await });

        tokio::task::spawn_blocking(move || {
            let mut app = crate::tests::test_app(format!("{url}/ai"));
            app.telegram_url = url;
            let app = Arc::new(app);
            let bot = |owner| Bot { token: "TOKEN".into(), owner, ..Bot::new(app.clone()) };
            let meals = || app.db.blocking_lock().prepare("SELECT * FROM meals").unwrap().query_map([], read_meal).unwrap().map(Result::unwrap).collect::<Vec<_>>();
            let last = || sent.lock().unwrap().last().cloned().unwrap();
            // 2026-12-22 17:30 UTC is 01:30 the next day in Singapore.
            let photo = |from: i64, chat: i64| json!({ "message": {
                "message_id": 1, "date": 1_797_960_600, "from": { "id": from }, "chat": { "id": chat }, "caption": "ate half",
                "photo": [{ "file_id": "small", "width": 240, "height": 320 }, { "file_id": "big", "width": 960, "height": 1280 }, { "file_id": "huge", "width": 1920, "height": 2560 }]
            }});
            bot(None).handle(&photo(7, 7));
            bot(Some(7)).handle(&photo(8, 8));
            bot(Some(7)).handle(&photo(7, -50));
            assert!(sent.lock().unwrap().is_empty() && meals().is_empty(), "strangers and groups get nothing");

            let bot = bot(Some(7));
            bot.handle(&photo(7, 7));
            bot.handle(&photo(7, 7));
            assert_eq!(meals().len(), 1, "a repeated message is logged once");
            let meal = &meals()[0];
            assert_eq!((meal.day.as_str(), meal.category.as_str(), meal.kcal), ("2026-12-23", "Snack", 590.0));
            assert_eq!(meal.photo, format!("{JPEG}{}", BASE64_STANDARD.encode(b"\xff\xd8\xffsmall")));
            assert!(last().1["text"].as_str().unwrap().contains("Likely 450 to 637 kcal"));

            let shown = json!({ "message_id": 100 + sent.lock().unwrap().len(), "date": 5, "chat": { "id": 7 } });
            let tap = |from: i64, data: &str| bot.handle(&json!({ "callback_query": { "id": "1", "from": { "id": from }, "message": shown, "data": data } }));
            tap(8, "Yes");
            tap(7, "Dinner");
            assert_eq!(meals()[0].category, "Dinner");
            assert_eq!(last().1["reply_markup"], keyboard("Dinner", "Breakdown"));
            tap(7, "Breakdown");
            let text = last().1["text"].as_str().unwrap().to_owned();
            assert!(text.ends_with("Breakdown\n• Noodles in gravy, 1 bowl: 540 kcal\n• Prawns, 3: 50 kcal"), "{text}");
            assert_eq!(last().1["reply_markup"], keyboard("Dinner", "Hide breakdown"));
            tap(7, "Hide breakdown");
            assert!(!last().1["text"].as_str().unwrap().contains("Prawns"));

            tap(7, "Edit");
            assert!(last().1["text"].as_str().unwrap().contains("Just type it"));
            let prompt = json!({ "message_id": 100 + sent.lock().unwrap().len(), "date": 5 });
            let reply = |id: i64, text: &str| bot.handle(&json!({ "message": { "message_id": id, "date": 6, "from": { "id": 7 }, "chat": { "id": 7 }, "text": text, "reply_to_message": prompt } }));
            reply(9, "I also had an egg");
            reply(9, "I also had an egg");
            assert_eq!((meals()[0].kcal, meals()[0].portion.as_str(), meals()[0].carbs), (680.0, "1 bowl and an egg", 58.0), "a repeated message adds one egg");
            let text = last().1["text"].as_str().unwrap().to_owned();
            assert!(text.contains("Day total: 680 kcal") && text.contains("Added an egg"));
            tap(7, "Breakdown");
            let text = last().1["text"].as_str().unwrap().to_owned();
            assert!(text.contains("• Prawns, 3: 50 kcal") && text.contains("• Egg, 1: 90 kcal"), "{text}");
            app.db.blocking_lock().execute("DELETE FROM breakdowns", []).unwrap();
            tap(7, "Breakdown");
            assert!(last().1["text"].as_str().unwrap().contains("no breakdown for this meal"));
            reply(10, "never mind");
            assert!(last().1["text"].as_str().unwrap().contains("nothing changed"));
            reply(11, "it's 99999");
            assert_eq!((meals()[0].kcal, meals()[0].food.as_str()), (680.0, "Laksa"), "impossible numbers are refused");

            tap(7, "Delete");
            assert_eq!(meals().len(), 1, "deleting asks first");
            tap(7, "Yes");
            assert!(meals().is_empty());
            assert!(last().1["text"].as_str().unwrap().starts_with("Deleted: Laksa"));
            for id in [21, 22, 23] {
                let mut album = photo(7, 7);
                album["message"]["message_id"] = id.into();
                album["message"]["media_group_id"] = "g".into();
                bot.handle(&album);
            }
            assert_eq!(meals().len(), 1, "an album is one meal");
            assert!(last().1["text"].as_str().unwrap().contains("An album counts as one meal"));
            app.db.blocking_lock().execute_batch("DELETE FROM meals; INSERT INTO meals VALUES (1, '2026-12-23', 'Lunch', 'Another', '', 1, 0, 0, 0, '')").unwrap();
            tap(7, "Yes");
            assert_eq!(meals().len(), 1, "old buttons never touch a newer meal with a reused number");
            let mut broken = photo(7, 7);
            broken["message"]["message_id"] = 31.into();
            broken["message"]["photo"][0]["file_id"] = "broken".into();
            bot.handle(&broken);
            assert_eq!(meals()[1].photo, format!("{JPEG}{}", BASE64_STANDARD.encode(b"\xff\xd8\xffbig")), "a meal never loses its photo silently");

            app.db.blocking_lock().execute("DELETE FROM meals", []).unwrap();
            let typed = |id: i64, text: &str| bot.handle(&json!({ "message": { "message_id": id, "date": 1_797_960_600, "from": { "id": 7 }, "chat": { "id": 7 }, "text": text } }));
            typed(41, "2 slices of bread for breakfast");
            typed(41, "2 slices of bread for breakfast");
            assert_eq!(meals().len(), 1, "a repeated message is logged once");
            let meal = &meals()[0];
            assert_eq!((meal.day.as_str(), meal.category.as_str(), meal.kcal, meal.photo.as_str()), ("2026-12-23", "Breakfast", 170.0, ""));
            assert_eq!(last().1["reply_markup"], keyboard("Breakfast", "Breakdown"));
            typed(42, "2 slices of bread");
            assert_eq!(meals()[1].category, "Snack", "without a meal, the time decides");
            typed(43, "hello");
            assert!(last().1["text"].as_str().unwrap().contains("nothing was logged"));
            typed(44, "/start");
            assert_eq!(last().1["text"], HELP);
            reply(45, "I only ate half");
            assert!(last().1["text"].as_str().unwrap().contains("can't find the meal you replied to"));
            assert_eq!(meals().len(), 2);
            typed(46, "1 Yakult for yesterday's snack");
            assert_eq!((meals()[2].day.as_str(), meals()[2].category.as_str()), ("2026-12-22", "Snack"));
            let text = last().1["text"].as_str().unwrap().to_owned();
            assert!(text.contains("Saved as Snack on 2026-12-22.\nDay total: 170 kcal"), "the total is for that day: {text}");
            typed(47, "lunch on 27 November");
            assert_eq!((meals()[3].day.as_str(), meals()[3].category.as_str()), ("2026-11-27", "Lunch"));
            for (id, bad) in [(48, "dinner tomorrow"), (49, "30 February"), (50, "some day")] {
                typed(id, bad);
                assert!(last().1["text"].as_str().unwrap().contains("nothing was logged"), "{bad}");
            }
            assert_eq!(meals().len(), 4, "an odd day never becomes today");
        })
        .await
        .unwrap();
    }
}
