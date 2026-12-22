//! Logs meals from photos sent to a Telegram bot. The app asks Telegram for messages, so no port is open to it.

use base64::{Engine, prelude::BASE64_STANDARD};

use super::*;

const HELP: &str = "Send a photo of your meal or its nutrition label (as a photo, not a file). \
A caption such as \"ate half\" helps the estimate.\n\nTo correct a meal, tap Edit under it.";
const EDIT_HELP: &str = "Reply with only the lines to change, or just a number for the calories. Change the amount, like \"2 servings\", and I'll adjust the rest.";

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

fn summary(db: &Connection, m: &Meal) -> Result<String, String> {
    let total: f64 = db.query_row("SELECT sum(kcal) FROM meals WHERE day = ?", [&m.day], |r| r.get(0)).map_err(text_of)?;
    let goal = daily_goal(db).map_err(text_of)?.map(|(goal, _)| format!(" of {goal:.0}")).unwrap_or_default();
    let portion = if m.portion.is_empty() { String::new() } else { format!(", {}", m.portion) };
    Ok(format!(
        "{}{portion}\n{:.0} kcal\nProtein {:.0} g, carbs {:.0} g, fat {:.0} g\n\nSaved as {} on {}.\nDay total: {total:.0}{goal} kcal",
        m.food, m.kcal, m.protein, m.carbs, m.fat, m.category, m.day
    ))
}

fn keyboard(category: &str) -> Value {
    let button = |data: &str| {
        let text = if data == category { format!("✓ {data}") } else { data.into() };
        json!({ "text": text, "callback_data": data })
    };
    json!({ "inline_keyboard": [
        [button("Breakfast"), button("Lunch")],
        [button("Dinner"), button("Snack")],
        [button("Edit"), button("Delete")]
    ]})
}

/// Splits "30 g" into 30 and "g".
fn split_number(text: &str) -> Option<(f64, &str)> {
    let end = text.find(|c: char| !c.is_ascii_digit() && c != '.' && c != ',').unwrap_or(text.len());
    Some((text[..end].replace(',', "").parse().ok()?, text[end..].trim()))
}

/// Splits "2 servings, 250 ml" into 2, "serving" and ", 250 ml". Also reads "1/2 bowl" and "half a bowl".
fn amount(portion: &str) -> Option<(f64, String, &str)> {
    let portion = portion.trim();
    let (number, rest) = match portion.get(..4) {
        Some(half) if half.eq_ignore_ascii_case("half") => (0.5, portion[4..].trim_start().trim_start_matches("a ")),
        _ => split_number(portion)?,
    };
    let (number, rest) = match rest.strip_prefix('/').and_then(split_number) {
        Some((below, rest)) => (number / below, rest),
        None => (number, rest),
    };
    let (unit, rest) = rest.split_at(rest.find(|c: char| !c.is_alphabetic()).unwrap_or(rest.len()));
    let known = number > 0.0 && number.is_finite() && !unit.is_empty();
    known.then(|| (number, unit.to_lowercase().trim_end_matches('s').to_owned(), rest))
}

/// Applies lines such as `Protein: 30 g`, `kcal 650` or a bare `650`. Changes nothing if any line is unclear.
/// A new amount of the same unit scales the numbers. Returns a note for the user when it couldn't.
fn apply_edit(meal: &mut Meal, text: &str) -> Result<&'static str, String> {
    let before = (amount(&meal.portion).map(|(n, unit, _)| (n, unit)), meal.portion.clone(), [meal.kcal, meal.protein, meal.carbs, meal.fat]);
    let mut changes = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let unclear = || format!("I couldn't read \"{line}\", so nothing changed. Reply with lines like:\n\nCalories: 650\nProtein: 30\nFood: Chicken rice");
        // "2 servings" alone, for a meal saved as "1 serving, 250 ml". Grams could mean protein, so they don't count.
        if let (Some((_, unit, "")), Some((_, old, rest))) = (amount(line), amount(&meal.portion))
            && unit == old && unit != "g"
        {
            changes.push(("portion", format!("{line}{rest}"), 0.0));
            continue;
        }
        let word = line.find(|c: char| !c.is_alphabetic()).unwrap_or(line.len());
        let value = line[word..].trim_start_matches([':', '=', ' ']).trim();
        // Either "protein 30 g" or "30 g protein".
        let (number, rest) = split_number(value).unzip();
        let rest = rest.unwrap_or_default().to_lowercase();
        let mut words: Vec<_> = rest.split_whitespace().filter(|w| !["g", "gram", "grams", "of"].contains(w)).collect();
        let first = line[..word].to_lowercase();
        let name = if !first.is_empty() { first.as_str() } else if rest.is_empty() { "kcal" } else { words.pop().unwrap_or_default() };
        let name = match name {
            "food" | "name" => "food",
            "portion" => "portion",
            "calories" | "calorie" | "kcal" | "cal" => "calories",
            "protein" => "protein",
            "carbs" | "carb" => "carbs",
            "fat" => "fat",
            _ => return Err(unclear()),
        };
        let is_text = name == "food" || name == "portion";
        let has_unit = name == "calories" && ["kcal", "cal", "calories"].contains(&words.join(" ").as_str());
        if is_text && first.is_empty() || !is_text && (number.is_none() || !words.is_empty() && !has_unit) {
            return Err(unclear());
        }
        changes.push((name, value.to_owned(), number.unwrap_or_default()));
    }
    for (name, value, number) in changes {
        match name {
            "food" => meal.food = value,
            "portion" => meal.portion = value,
            "calories" => meal.kcal = number,
            "protein" => meal.protein = number,
            "carbs" => meal.carbs = number,
            _ => meal.fat = number,
        }
    }
    let (old_amount, old_portion, old) = before;
    let now = [&mut meal.kcal, &mut meal.protein, &mut meal.carbs, &mut meal.fat];
    // Numbers the user typed win. A copied line that repeats the old number doesn't count as typed.
    if meal.portion == old_portion || now.iter().zip(old).any(|(now, old)| **now != old) {
        return Ok("");
    }
    match (old_amount, amount(&meal.portion)) {
        (Some((from, unit)), Some((to, same, _))) if unit == same => {
            now.into_iter().for_each(|n| *n *= to / from);
            Ok("")
        }
        _ => Ok("\n\nI changed the portion but not the calories. If they should change too, reply with the new number."),
    }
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
        let meal = linked_meal(&self.app.db.blocking_lock(), &key(&message["reply_to_message"]))?;
        let (Some(mut meal), Some(text)) = (meal, message["text"].as_str()) else {
            return self.say(HELP).map(|_| ());
        };
        let note = apply_edit(&mut meal, text)?;
        update_meal(&self.app.db.blocking_lock(), meal.id, &meal).map_err(text_of)?;
        self.show(&meal, note)
    }

    fn log_photo(&self, message: &Value, sizes: &[Value]) -> Result<(), String> {
        // Telegram sends an album as one message per photo. They share this ID.
        let album = message["media_group_id"].as_str().map(|id| format!("album-{id}"));
        let saved = {
            let db = self.app.db.blocking_lock();
            if linked_meal(&db, &key(message))?.is_some() {
                return Ok(()); // Telegram repeats a message if the app stopped before confirming it
            }
            if let Some(album) = &album && linked_meal(&db, album)?.is_some() {
                return Ok(()); // already logged from an earlier photo
            }
            saved_meals(&db).map_err(text_of)?
        };
        let _ = self.call("sendChatAction", json!({ "chat_id": self.owner, "action": "typing" }));
        // Telegram offers each photo in several sizes, smallest first.
        let size = |limit: i64| {
            let fits = |p: &&Value| p["width"].as_i64().max(p["height"].as_i64()) <= Some(limit);
            sizes.iter().rfind(fits).or(sizes.first()).unwrap_or(&Value::Null)
        };
        let scan = Scan { photo: self.download(size(1280))?, note: message["caption"].as_str().unwrap_or_default().into() };
        let found = ask_ai(&self.app, &saved, &scan)?;
        let photo = self.download(size(400)).unwrap_or_default();

        let meal = {
            let mut db = self.app.db.blocking_lock();
            // Singapore time, from when the photo was sent. The hours match the web page's.
            let (day, hour): (String, i64) = db
                .query_row(
                    "SELECT date(?1, 'unixepoch', '+8 hours'), CAST(strftime('%H', ?1, 'unixepoch', '+8 hours') AS INTEGER)",
                    [message["date"].as_i64()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(text_of)?;
            let category = match hour {
                5..11 => "Breakfast",
                11..16 => "Lunch",
                16..22 => "Dinner",
                _ => "Snack",
            };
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
            };
            let both = db.transaction().map_err(text_of)?;
            meal.id = insert_meal(&both, &meal).map_err(text_of)?;
            link(&both, &key(message), meal.id)?;
            if let Some(album) = &album {
                link(&both, album, meal.id)?;
            }
            both.commit().map_err(text_of)?;
            meal
        };
        let once = if album.is_some() { "\n\nAn album counts as one meal, from one photo. Send different meals separately." } else { "" };
        self.show(&meal, &format!("\n\nLikely {:.0} to {:.0} kcal. {}{once}", found.kcal_low, found.kcal_high, found.assumptions))
    }

    fn show(&self, meal: &Meal, extra: &str) -> Result<(), String> {
        let text = summary(&self.app.db.blocking_lock(), meal)? + extra;
        let sent = self.call("sendMessage", json!({ "chat_id": self.owner, "text": text, "reply_markup": keyboard(&meal.category) }))?;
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
            self.call(method, body).map(|_| ())
        };
        match choice {
            "Edit" => {
                let text = format!(
                    "{EDIT_HELP}\n\nFood: {}\nPortion: {}\nCalories: {}\nProtein: {}\nCarbs: {}\nFat: {}",
                    meal.food, meal.portion, meal.kcal, meal.protein, meal.carbs, meal.fat
                );
                let sent = self.call("sendMessage", json!({ "chat_id": self.owner, "text": text, "reply_markup": { "force_reply": true } }))?;
                link(&self.app.db.blocking_lock(), &key(&sent), meal.id)
            }
            "Delete" => change("editMessageReplyMarkup", None, json!({ "inline_keyboard": [[
                { "text": "Yes, delete it", "callback_data": "Yes" }, { "text": "Keep it", "callback_data": "Keep" }
            ]]})),
            "Keep" => change("editMessageReplyMarkup", None, keyboard(&meal.category)),
            "Yes" => {
                self.app.db.blocking_lock().execute("DELETE FROM meals WHERE id = ?", [meal.id]).map_err(text_of)?;
                change("editMessageText", Some(format!("Deleted: {}, {:.0} kcal", meal.food, meal.kcal)), json!({ "inline_keyboard": [] }))
            }
            same if same == meal.category => Ok(()),
            category => {
                meal.category = category.into();
                let text = {
                    let db = self.app.db.blocking_lock();
                    update_meal(&db, meal.id, &meal).map_err(text_of)?;
                    summary(&db, &meal)?
                };
                change("editMessageText", Some(text), keyboard(category))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as Sync;

    fn laksa() -> Meal {
        let text = String::from;
        Meal { id: 0, day: text("2026-12-22"), category: text("Lunch"), food: text("Laksa"), portion: text("1 bowl"), kcal: 590.0, protein: 17.0, carbs: 58.0, fat: 32.0, photo: text("") }
    }

    #[test]
    fn edits_change_only_what_was_sent() {
        let mut m = laksa();
        apply_edit(&mut m, "1,650").unwrap();
        apply_edit(&mut m, "protein 30g\nFood: Curry laksa: large\nfat = 2.5").unwrap();
        assert_eq!((m.kcal, m.protein, m.carbs, m.fat), (1650.0, 30.0, 58.0, 2.5));
        assert_eq!((m.food.as_str(), m.portion.as_str()), ("Curry laksa: large", "1 bowl"));
        apply_edit(&mut m, "600 kcal").unwrap();
        apply_edit(&mut m, "31g protein\n5 grams of fat\n610 calories").unwrap();
        assert_eq!((m.kcal, m.protein, m.fat), (610.0, 31.0, 5.0));
        apply_edit(&mut m, "600").unwrap();
        for unclear in ["ate half", "carbs: lots", "calories nan", "carbs 10\nwhat", "+100", "-50", "30g", "30 g sugar", "2 eggs", "carbs 10 less", "100 less calories"] {
            assert!(apply_edit(&mut m, unclear).is_err(), "{unclear}");
        }
        assert_eq!((m.kcal, m.carbs), (600.0, 58.0));
    }

    #[test]
    fn a_new_amount_scales_the_numbers() {
        let edit = |portion: &str, text: &str| {
            let mut m = Meal { portion: portion.into(), kcal: 95.0, protein: 0.0, carbs: 23.8, fat: 0.0, ..laksa() };
            let note = apply_edit(&mut m, text).unwrap();
            (m.portion, m.kcal, (m.carbs * 10.0).round() / 10.0, note.is_empty())
        };
        let tea = "1 serving, 250 ml (1 glass) per label";
        let two = "2 servings, 250 ml (1 glass) per label";
        let doubled = (two.to_owned(), 190.0, 47.6, true);
        assert_eq!(edit(tea, &format!("Portion: {two}")), doubled);
        assert_eq!(edit(tea, "2 servings"), doubled);
        assert_eq!(edit(tea, &format!("Food: Iced tea\nPortion: {two}\nCalories: 95\nProtein: 0\nCarbs: 23.8\nFat: 0")), doubled, "a copied list");
        assert_eq!(edit(two, "1 serving").1, 47.5);
        assert_eq!(edit("250 ml", "portion 500ml").1, 190.0);
        assert_eq!(edit("1 bowl", "Portion: 1/2 bowl").1, 47.5);
        assert_eq!(edit("1 bowl", "Portion: Half a bowl").1, 47.5);
        assert_eq!(edit(tea, "2 servings\nCalories: 200"), (two.into(), 200.0, 23.8, true), "typed numbers win");
        assert_eq!(edit(tea, "Portion: 1 serving"), ("1 serving".into(), 95.0, 23.8, true), "same amount");
        for (from, to) in [("1 plate", "2 bowls"), ("A bowl", "2 bowls"), ("1 bowl", "large bowl"), ("1 bowl", "0 bowls"), ("1 bowl", "1/0 bowl"), ("1 bowl", "半碗")] {
            assert_eq!(edit(from, &format!("Portion: {to}")), (to.into(), 95.0, 23.8, false), "{from} to {to}");
        }
    }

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
            assert_eq!(content[1]["text"], "Note from the user: ate half");
            assert_eq!(content[0]["source"]["data"], BASE64_STANDARD.encode(b"\xff\xd8\xffbig"), "the AI gets the large size");
            let found = r#"{"food":"Laksa","portion":"1 bowl","kcal":590,"kcal_low":450,"kcal_high":740,"protein":17,"carbs":58,"fat":32,"matched":"","assumptions":"Prawns"}"#;
            Json(json!({ "content": [{ "type": "text", "text": found }] }))
        }
        let sent = Sent::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .route("/ai", post(ai))
            .route("/botTOKEN/{method}", post(telegram))
            .route("/file/botTOKEN/{name}", get(|Path(name): Path<String>| async move { [b"\xff\xd8\xff".as_slice(), name.as_bytes()].concat() }))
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
            assert!(last().1["text"].as_str().unwrap().contains("Likely 450 to 740 kcal"));

            let shown = json!({ "message_id": 100 + sent.lock().unwrap().len(), "date": 5, "chat": { "id": 7 } });
            let tap = |from: i64, data: &str| bot.handle(&json!({ "callback_query": { "id": "1", "from": { "id": from }, "message": shown, "data": data } }));
            tap(8, "Yes");
            tap(7, "Dinner");
            assert_eq!(meals()[0].category, "Dinner");
            assert_eq!(last().1["reply_markup"], keyboard("Dinner"));

            tap(7, "Edit");
            assert!(last().1["text"].as_str().unwrap().contains("Calories: 590"));
            let prompt = json!({ "message_id": 100 + sent.lock().unwrap().len(), "date": 5 });
            let reply = |text: &str| bot.handle(&json!({ "message": { "message_id": 9, "date": 6, "from": { "id": 7 }, "chat": { "id": 7 }, "text": text, "reply_to_message": prompt } }));
            reply("650\nprotein 30");
            assert_eq!((meals()[0].kcal, meals()[0].protein, meals()[0].carbs), (650.0, 30.0, 58.0));
            assert!(last().1["text"].as_str().unwrap().contains("Day total: 650 kcal"));
            reply("2 bowls");
            assert_eq!((meals()[0].portion.as_str(), meals()[0].kcal), ("2 bowls", 1300.0));
            assert!(last().1["text"].as_str().unwrap().contains("Day total: 1300 kcal"));
            reply("1 bowl");
            reply("99999");
            assert_eq!(meals()[0].kcal, 650.0, "impossible numbers are refused");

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
        })
        .await
        .unwrap();
    }
}
