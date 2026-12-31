mod telegram;

use std::{
    env, fs,
    path::{Path as FilePath, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

const DISHES: &str = include_str!("../dishes.csv");
const PROMPT: &str = "You estimate calories for meals eaten in Singapore, from one photo. \
Name the dish as a local would. Judge the portion from the plate, bowl and cutlery. Count everything visible, \
including drinks, sauces and sides, and allow for cooking oil and coconut milk you cannot see. \
If a dish in the reference list matches, start from its calories, adjust for the visible portion and toppings, \
and put its name in `matched`; otherwise leave `matched` empty. \
If the photo shows a nutrition label, copy its numbers instead of estimating: use the per-serving column, \
multiply by the servings eaten if the note says so, otherwise assume one serving, and say which in `portion`. \
The user's note overrides what you see, for example `ate half`. \
If there is no food in the photo, return an empty `food` and zeros.";

const TEXT_PROMPT: &str = "You estimate calories for food and drink eaten in Singapore, from what the user typed. There is no photo. \
Name the dish as a local would. Use the amounts the user gives, otherwise assume one ordinary serving. \
Count spreads, sauces, sugar and cooking oil only if the user names them or the dish normally has them. \
If a dish in the reference list matches, start from its calories, adjust for the amount and extras, \
and put its name in `matched`; otherwise leave `matched` empty. Calories the user gives are final. \
If the words name no food or drink, only ask a question, or only correct an earlier meal, return an empty `food` and zeros.";

/// Follows either prompt above.
const RULES: &str = "State what you had to assume in `assumptions`, in under 20 words. \
If the user says which meal it was, put Breakfast, Lunch, Dinner or Snack in `meal`; otherwise leave `meal` empty. \
If the user says which day it was, such as `yesterday`, `on Monday` or `27 December`, put that date in `eaten_on` as YYYY-MM-DD, \
going by the list of recent days. A date without a year is the latest one that isn't in the future. If the user names no day, leave `eaten_on` empty. \
The day and the meal are never part of `food` or `portion`. \
In `items`, list the base dish and its extras, each once with its amount and calories. \
Keep an ordinary dish whole: lontong, laksa or chicken rice is one item, never its gravy, rice cake or oil. \
Anything added to the usual dish is its own item: tom yum noodles with fried egg and shrimp are `Tom yum noodles`, `Fried egg` and `Shrimp`. \
A box or plate of separate foods has no base dish: list the rice and each kind of stick, meat, side or drink. \
Include every food the note names. If the reference list has an item, use its calories. At most 20 items, and they must add up to kcal. \
kcal is your best estimate, and kcal_low and kcal_high are a realistic range around it. \
If the calories come from a label or the user's note, set all three to the same number. Macros are grams.";

const EDIT_PROMPT: &str = "You correct one saved meal eaten in Singapore. You get the meal as it is saved now, and what the user says \
is wrong or missing. Return the whole meal after the correction. Change only what the user's words affect, and copy everything else exactly. \
If the amount eaten changes, scale kcal and every macro from the saved numbers, and update `portion`. \
If something was added or left out, add or subtract its calories and macros, and mention it in `portion`. \
If it was a different dish, rename it and estimate it again, using the reference list if it has that dish. \
Numbers the user gives are final. Correct `items`, its parts, in the same way, so that they add up to the new kcal. \
If `items` is empty, split the corrected meal into its parts. In `assumptions`, say what you changed, in under 20 words. Leave `meal` and `eaten_on` empty. \
If the user's words don't ask for a change to the food, amount or numbers, return an empty `food` and zeros.";

const JPEG: &str = "data:image/jpeg;base64,";

struct App {
    db: Mutex<Connection>,
    /// Used until the user uploads a list of their own.
    dishes: String,
    login: Mutex<()>,
    ai_url: String,
    telegram_url: String,
    settings: RwLock<Settings>,
}

impl App {
    fn settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }
}

/// What the settings page can change while the app runs. An empty password means nobody has set the app up yet.
#[derive(Clone)]
struct Settings {
    session: String,
    password: String,
    ai_key: String,
    ai_model: String,
    telegram_token: String,
    telegram_user: Option<i64>,
}
type Shared = State<Arc<App>>;

struct Error(StatusCode, String);

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
            return Error(StatusCode::BAD_REQUEST, "Check the name, date and numbers.".into());
        }
        eprintln!("database: {e}");
        Error(StatusCode::INTERNAL_SERVER_ERROR, "The database had a problem. Your change was not saved.".into())
    }
}

#[derive(Serialize, Deserialize)]
struct Meal {
    #[serde(default)]
    id: i64,
    day: String,
    category: String,
    food: String,
    portion: String,
    kcal: f64,
    protein: f64,
    carbs: f64,
    fat: f64,
    /// Small JPEG as a data URL, or empty.
    photo: String,
    /// Its breakdown. Only new meals and the day's list carry it.
    #[serde(default)]
    items: Vec<Item>,
}

#[derive(Serialize, Deserialize)]
struct Estimate {
    food: String,
    portion: String,
    kcal: f64,
    kcal_low: f64,
    kcal_high: f64,
    protein: f64,
    carbs: f64,
    fat: f64,
    matched: String,
    assumptions: String,
    /// Which meal the user said it was, or empty.
    #[serde(default)]
    meal: String,
    /// The date the user said it was, or empty. Only the Telegram bot uses it; the web page has its own date field.
    #[serde(default)]
    eaten_on: String,
    #[serde(default)]
    items: Vec<Item>,
}

/// One part of a meal, such as the rice.
#[derive(Serialize, Deserialize)]
struct Item {
    name: String,
    amount: String,
    kcal: f64,
}

/// Everything is optional: someone may only want to type in their own goal.
#[derive(Default, Serialize, Deserialize)]
struct Profile {
    sex: Option<String>,
    birth_year: Option<i64>,
    height: Option<f64>,
    activity: Option<String>,
    aim: Option<String>,
    own_goal: Option<f64>,
}

#[derive(Serialize, Deserialize)]
struct Weight {
    day: String,
    kg: f64,
}

/// US dollars per million tokens.
#[derive(Deserialize)]
struct Price {
    model: String,
    input: f64,
    output: f64,
}

#[derive(Deserialize)]
struct Login {
    password: String,
}

/// An empty password, key or token means "keep the saved one".
#[derive(Deserialize)]
struct NewSettings {
    current_password: String,
    app_password: String,
    ai_key: String,
    ai_model: String,
    telegram_token: String,
    telegram_user: String,
    telegram_off: bool,
    backup_every: String,
    meal_times: [String; 6],
    lean: String,
}

#[derive(Deserialize)]
struct Scan {
    photo: String,
    note: String,
    /// Today and the days before it with their dates, so the AI can work out "yesterday". Set by the Telegram bot.
    #[serde(skip)]
    days: String,
}

#[derive(Deserialize)]
struct Range {
    day: String,
    from: String,
    to: String,
}

fn open_db(path: &str) -> rusqlite::Result<Connection> {
    let db = Connection::open(path)?;
    db.execute_batch(
        "PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS meals (
            id INTEGER PRIMARY KEY,
            day TEXT NOT NULL CHECK (day IS date(day)),
            category TEXT NOT NULL CHECK (category IN ('Breakfast', 'Lunch', 'Dinner', 'Snack')),
            food TEXT NOT NULL CHECK (length(trim(food)) BETWEEN 1 AND 200),
            portion TEXT NOT NULL CHECK (length(portion) <= 200),
            kcal REAL NOT NULL CHECK (kcal BETWEEN 0 AND 20000),
            protein REAL NOT NULL CHECK (protein BETWEEN 0 AND 2000),
            carbs REAL NOT NULL CHECK (carbs BETWEEN 0 AND 2000),
            fat REAL NOT NULL CHECK (fat BETWEEN 0 AND 2000),
            photo TEXT NOT NULL CHECK (photo = '' OR photo GLOB 'data:image/jpeg;base64,*')
        );
        CREATE INDEX IF NOT EXISTS meals_day ON meals (day);
        CREATE TABLE IF NOT EXISTS weights (
            day TEXT PRIMARY KEY NOT NULL CHECK (day IS date(day)),
            kg REAL NOT NULL CHECK (kg BETWEEN 20 AND 400)
        );
        CREATE TABLE IF NOT EXISTS profile (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            sex TEXT CHECK (sex IN ('male', 'female')),
            birth_year INTEGER CHECK (birth_year BETWEEN 1900 AND 2100),
            height REAL CHECK (height BETWEEN 100 AND 250),
            activity TEXT CHECK (activity IN ('low', 'light', 'moderate', 'high')),
            aim TEXT CHECK (aim IN ('lose', 'keep', 'gain')),
            own_goal REAL CHECK (own_goal BETWEEN 800 AND 10000)
        );
        CREATE TABLE IF NOT EXISTS settings (
            name TEXT PRIMARY KEY NOT NULL,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS telegram (
            message TEXT PRIMARY KEY NOT NULL,
            meal INTEGER NOT NULL REFERENCES meals ON DELETE CASCADE
        );
        CREATE TABLE IF NOT EXISTS breakdowns (
            meal INTEGER PRIMARY KEY REFERENCES meals ON DELETE CASCADE,
            items TEXT NOT NULL
        );
        -- A breakdown describes one version of a meal. Whoever changes the meal can save a new one.
        CREATE TRIGGER IF NOT EXISTS old_breakdown AFTER UPDATE ON meals
        WHEN old.food <> new.food OR old.portion <> new.portion OR old.kcal <> new.kcal
        BEGIN DELETE FROM breakdowns WHERE meal = old.id; END;
        CREATE TABLE IF NOT EXISTS scans (
            at INTEGER NOT NULL DEFAULT (unixepoch()),
            model TEXT NOT NULL,
            input INTEGER NOT NULL,
            output INTEGER NOT NULL,
            cost REAL
        );
        CREATE TABLE IF NOT EXISTS prices (
            model TEXT PRIMARY KEY NOT NULL CHECK (length(model) BETWEEN 1 AND 200),
            input REAL NOT NULL CHECK (input BETWEEN 0 AND 10000),
            output REAL NOT NULL CHECK (output BETWEEN 0 AND 10000)
        );",
    )?;
    Ok(db)
}

/// Daily calories by the Mifflin-St Jeor formula, with a note when the answer was held back. Adults only.
fn suggest_goal(p: &Profile, kg: f64, year: i64) -> Option<(f64, &'static str)> {
    let (height, age) = (p.height?, year - p.birth_year?);
    if age < 18 {
        return None;
    }
    let (sex, lowest) = if p.sex.as_deref()? == "male" { (5.0, 1500.0) } else { (-161.0, 1200.0) };
    let activity = match p.activity.as_deref()? {
        "low" => 1.2,
        "light" => 1.375,
        "moderate" => 1.55,
        _ => 1.725,
    };
    let steady = (10.0 * kg + 6.25 * height - 5.0 * age as f64 + sex) * activity;
    let underweight = kg / (height / 100.0).powi(2) < 18.5;
    let aim = p.aim.as_deref()?;
    let target = match aim {
        "lose" if !underweight => steady - 500.0,
        "gain" => steady + 300.0,
        _ => steady,
    };
    let goal = target.max(lowest);
    let note = if aim == "lose" && underweight {
        "Your weight is already low for your height, so this goal doesn't cut calories."
    } else if aim == "lose" && lowest >= steady {
        "This is the lowest goal the app will suggest, but it's about what you burn or more, so you may not lose weight on it. A doctor or dietitian can help."
    } else if goal > target {
        "This is the lowest goal the app will suggest."
    } else {
        ""
    };
    Some(((goal / 10.0).round() * 10.0, note))
}

fn read_profile(db: &Connection) -> rusqlite::Result<Profile> {
    db.query_row("SELECT sex, birth_year, height, activity, aim, own_goal FROM profile", [], |r| {
        Ok(Profile {
            sex: r.get(0)?,
            birth_year: r.get(1)?,
            height: r.get(2)?,
            activity: r.get(3)?,
            aim: r.get(4)?,
            own_goal: r.get(5)?,
        })
    })
    .optional()
    .map(Option::unwrap_or_default)
}

/// The user's own goal, or one worked out from their latest weight.
fn daily_goal(db: &Connection) -> rusqlite::Result<Option<(f64, &'static str)>> {
    let profile = read_profile(db)?;
    if let Some(own) = profile.own_goal {
        return Ok(Some((own, "")));
    }
    let latest = db
        .query_row("SELECT kg, CAST(strftime('%Y', 'now') AS INTEGER) FROM weights ORDER BY day DESC LIMIT 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    Ok(latest.and_then(|(kg, year)| suggest_goal(&profile, kg, year)))
}

async fn me(State(app): Shared) -> Result<Json<Value>, Error> {
    let db = app.db.lock().await;
    let weights = db
        .prepare("SELECT day, kg FROM weights ORDER BY day")?
        .query_map([], |r| Ok(Weight { day: r.get(0)?, kg: r.get(1)? }))?
        .collect::<Result<Vec<_>, _>>()?;
    let (goal, note) = daily_goal(&db)?.unzip();
    Ok(Json(json!({ "profile": read_profile(&db)?, "weights": weights, "goal": goal, "note": note })))
}

async fn save_me(State(app): Shared, Json(p): Json<Profile>) -> Result<StatusCode, Error> {
    app.db.lock().await.execute(
        "INSERT OR REPLACE INTO profile (id, sex, birth_year, height, activity, aim, own_goal) VALUES (1, ?, ?, ?, ?, ?, ?)",
        params![p.sex, p.birth_year, p.height, p.activity, p.aim, p.own_goal],
    )?;
    Ok(StatusCode::NO_CONTENT)
}

async fn save_weight(State(app): Shared, Json(w): Json<Weight>) -> Result<StatusCode, Error> {
    app.db.lock().await.execute("INSERT OR REPLACE INTO weights (day, kg) VALUES (?, ?)", params![w.day, w.kg])?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_weight(State(app): Shared, Path(day): Path<String>) -> Result<StatusCode, Error> {
    app.db.lock().await.execute("DELETE FROM weights WHERE day = ?", [day])?;
    Ok(StatusCode::NO_CONTENT)
}

/// Quotes a CSV cell. A leading apostrophe stops spreadsheets from running text such as `=1+1` as a formula.
fn csv_cell(text: &str) -> String {
    let guard = if text.starts_with(['=', '+', '-', '@', '\t', '\r']) { "'" } else { "" };
    format!("\"{guard}{}\"", text.replace('"', "\"\""))
}

/// The byte order mark makes Excel read Chinese dish names correctly.
/// Cells of a CSV file. Quoted cells may hold commas, quotes and line breaks.
fn read_csv(text: &str) -> Vec<Vec<String>> {
    let (mut rows, mut quoted) = (vec![vec![String::new()]], false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let row = rows.last_mut().unwrap();
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => row.last_mut().unwrap().push(chars.next().unwrap()),
            '"' => quoted = !quoted,
            ',' if !quoted => row.push(String::new()),
            '\n' if !quoted => rows.push(vec![String::new()]),
            '\r' => {}
            _ => row.last_mut().unwrap().push(c),
        }
    }
    rows
}

/// The dish list as the AI reads it, one "food | portion | 123 kcal" a line.
/// Takes a CSV with food, portion and kcal columns, or a text file already in that form.
fn dish_lines(text: &str) -> Result<String, String> {
    let text = text.trim_start_matches('\u{feff}').trim();
    let rows = read_csv(text);
    let column = |name: &str| rows[0].iter().position(|cell| cell.trim().eq_ignore_ascii_case(name));
    let dishes: Vec<Vec<&str>> = if let (Some(food), Some(portion), Some(kcal)) = (column("food"), column("portion"), column("kcal")) {
        rows[1..].iter().map(|row| [food, portion, kcal].map(|i| row.get(i).map_or("", |cell| cell.as_str())).to_vec()).collect()
    } else if text.contains('|') {
        text.lines().map(|line| line.split('|').collect()).collect()
    } else {
        return Err("That isn't a dish list. The first row needs the columns food, portion and kcal.".into());
    };
    let mut lines = Vec::new();
    for (i, dish) in dishes.iter().enumerate().filter(|(_, dish)| dish.iter().any(|cell| !cell.trim().is_empty())) {
        let [food, portion, kcal] = dish[..] else { return Err(format!("Dish {} needs a food, a portion and calories.", i + 1)) };
        let [food, portion] = [food, portion].map(|cell| cell.split_whitespace().collect::<Vec<_>>().join(" "));
        let kcal = kcal.trim().trim_end_matches("kcal").trim_end().parse().ok().filter(|kcal| (0.0..=20_000.0).contains(kcal));
        let (false, Some(kcal)) = (food.is_empty(), kcal) else {
            return Err(format!("Dish {} ({food}) needs a name, and its calories as a plain number.", i + 1));
        };
        let kcal: f64 = kcal;
        lines.push(format!("{food} | {portion} | {kcal:.0} kcal"));
    }
    let lines = lines.join("\n");
    match lines.len() {
        0 => Err("That list has no dishes in it.".into()),
        // The whole list goes to the AI with every photo, so a huge one makes each scan slow and dear.
        size if size > 150_000 => Err("That list is too long to send with every photo. Keep it under about 2,000 dishes.".into()),
        _ => Ok(lines),
    }
}

/// The list in use: the user's own, or the one that came with the app.
fn dish_list(app: &App, db: &Connection) -> rusqlite::Result<String> {
    let text = setting_or(db, "DISHES", &app.dishes)?;
    Ok(dish_lines(&text).unwrap_or(text))
}

async fn save_dishes(State(app): Shared, Json(text): Json<String>) -> Result<Json<usize>, Error> {
    let lines = dish_lines(&text).map_err(|e| Error(StatusCode::BAD_REQUEST, format!("{e} Your list wasn't changed.")))?;
    save_setting(&*app.db.lock().await, "DISHES", &text)?;
    Ok(Json(lines.lines().count()))
}

async fn export_dishes(State(app): Shared) -> Result<impl IntoResponse, Error> {
    let list = dish_list(&app, &*app.db.lock().await)?;
    let rows = list.lines().map(|line| {
        let mut cells = line.splitn(3, " | ");
        let mut next = || cells.next().unwrap_or_default();
        format!("{},{},{}\r\n", csv_cell(next()), csv_cell(next()), next().trim_end_matches(" kcal"))
    });
    Ok(csv_file("dishes", "food,portion,kcal", rows.collect()))
}

fn csv_file(name: &str, header: &str, rows: Vec<String>) -> impl IntoResponse + use<> {
    let headers = [
        (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
        (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}.csv\"")),
    ];
    (headers, format!("\u{feff}{header}\r\n{}", rows.concat()))
}

async fn export_meals(State(app): Shared) -> Result<impl IntoResponse, Error> {
    let db = app.db.lock().await;
    let rows = db
        .prepare("SELECT day, category, food, portion, round(kcal, 1), round(protein, 1), round(carbs, 1), round(fat, 1) FROM meals ORDER BY day, id")?
        .query_map([], |r| {
            let text = |i| r.get::<_, String>(i).map(|t| csv_cell(&t));
            let number = |i| r.get::<_, f64>(i);
            Ok(format!(
                "{},{},{},{},{},{},{},{}\r\n",
                text(0)?, text(1)?, text(2)?, text(3)?, number(4)?, number(5)?, number(6)?, number(7)?
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(csv_file("meals", "Date,Meal,Food,Portion,Calories,Protein (g),Carbs (g),Fat (g)", rows))
}

async fn export_weights(State(app): Shared) -> Result<impl IntoResponse, Error> {
    let db = app.db.lock().await;
    let rows = db
        .prepare("SELECT day, kg FROM weights ORDER BY day")?
        .query_map([], |r| Ok(format!("{},{}\r\n", r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(csv_file("weight", "Date,Weight (kg)", rows))
}

type AnyError = Box<dyn std::error::Error + Send + Sync>;

fn backup_folder(db: &Connection) -> PathBuf {
    FilePath::new(db.path().unwrap_or_default()).with_file_name("backups")
}

/// Days that have an automatic backup, oldest first.
fn backup_days(folder: &FilePath) -> std::io::Result<Vec<String>> {
    let mut days = Vec::new();
    for file in fs::read_dir(folder)? {
        let name = file?.file_name().to_string_lossy().into_owned();
        days.extend(name.strip_prefix("meals-").and_then(|n| n.strip_suffix(".db")).filter(|d| d.len() == 10).map(String::from));
    }
    days.sort();
    Ok(days)
}

fn singapore_day(db: &Connection) -> rusqlite::Result<String> {
    db.query_row("SELECT date('now', '+8 hours')", [], |r| r.get(0))
}

/// Copies the database to a new file. A copy cut short never takes the real name.
fn copy_db(db: &Connection, to: &FilePath) -> Result<(), AnyError> {
    let unfinished = to.with_extension("tmp");
    fs::create_dir_all(backup_folder(db))?;
    if unfinished.exists() {
        fs::remove_file(&unfinished)?;
    }
    db.execute("VACUUM INTO ?", [unfinished.to_str().ok_or("the backup folder's name can't be used")?])?;
    Ok(fs::rename(unfinished, to)?)
}

fn setting_or(db: &Connection, name: &str, default: &str) -> rusqlite::Result<String> {
    db.query_row("SELECT coalesce((SELECT value FROM settings WHERE name = ?), ?)", [name, default], |r| r.get(0))
}

/// Days between automatic backups, as chosen in the settings.
fn backup_every(db: &Connection) -> rusqlite::Result<String> {
    setting_or(db, "BACKUP_EVERY", "7")
}

/// When breakfast, lunch and dinner start and end, in that order, like "05:00".
fn meal_times(db: &Connection) -> rusqlite::Result<Vec<String>> {
    Ok(setting_or(db, "MEAL_TIMES", "05:00 11:00 11:00 16:00 16:00 22:00")?.split(' ').map(String::from).collect())
}

/// The end isn't included. A meal may run past midnight.
fn within(time: &str, from: &str, to: &str) -> bool {
    if from < to { from <= time && time < to } else { from <= time || time < to }
}

/// The web page's `mealAt` follows the same rule.
fn meal_at(times: &[String], time: &str) -> &'static str {
    let mut meals = ["Breakfast", "Lunch", "Dinner"].into_iter().zip(times.chunks(2));
    meals.find(|(_, t)| within(time, &t[0], &t[1])).map_or("Snack", |(meal, _)| meal)
}

fn meal_times_are_valid(times: &[String; 6]) -> bool {
    let is_time = |t: &String| matches!(t.as_bytes(), [h @ b'0'..=b'2', m @ b'0'..=b'9', b':', b'0'..=b'5', b'0'..=b'9'] if *h < b'2' || *m < b'4');
    let meals = || times.chunks(2).enumerate();
    // Two meals overlap when one starts during the other.
    let overlap = meals().any(|(i, a)| a[0] == a[1] || meals().any(|(j, b)| i != j && within(&b[0], &a[0], &a[1])));
    times.iter().all(is_time) && !overlap
}

/// Makes a backup if the newest one is old enough, and keeps the newest two.
fn backup_if_due(db: &Connection) -> Result<(), AnyError> {
    let due: String = db.query_row("SELECT date('now', '+8 hours', '-' || ? || ' days')", [backup_every(db)?], |r| r.get(0))?;
    let folder = backup_folder(db);
    let file = |day: &str| folder.join(format!("meals-{day}.db"));
    fs::create_dir_all(&folder)?;
    if backup_days(&folder)?.last().is_none_or(|newest| *newest <= due) {
        copy_db(db, &file(&singapore_day(db)?))?;
    }
    for day in backup_days(&folder)?.iter().rev().skip(2) {
        fs::remove_file(file(day))?;
    }
    Ok(())
}

/// A copy to download, without the password and keys: it will sit in a downloads folder.
fn backup_to_download(db: &Connection) -> Result<Vec<u8>, AnyError> {
    let file = backup_folder(db).join("download.db");
    copy_db(db, &file)?;
    let cleaned = Connection::open(&file).and_then(|copy| {
        // secure_delete overwrites what it deletes; the journal would hold the keys on disk.
        copy.execute_batch(
            "PRAGMA secure_delete = ON; PRAGMA journal_mode = MEMORY;
            DELETE FROM settings WHERE name IN ('APP_PASSWORD', 'AI_KEY', 'TELEGRAM_TOKEN');",
        )
    });
    let bytes = fs::read(&file);
    fs::remove_file(&file)?;
    cleaned?;
    Ok(bytes?)
}

/// Replaces everything with a backup, after keeping a copy of what was there. The app must be stopped.
fn restore(db: Connection, from: &str) -> Result<PathBuf, AnyError> {
    let backup = Connection::open_with_flags(from, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let health: String = backup.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if health != "ok" {
        return Err("that backup is damaged".into());
    }
    backup.query_row("SELECT count(*) FROM meals", [], |_| Ok(()))?;
    drop(backup);
    // Read first: undoing a restore restores the very file that the next copy replaces.
    let bytes = fs::read(from)?;
    let (path, before) = (db.path().unwrap_or_default().to_owned(), backup_folder(&db).join("before-restore.db"));
    copy_db(&db, &before)?;
    drop(db);
    // Writing into the existing file keeps its owner, which matters in Docker.
    fs::write(path, bytes)?;
    Ok(before)
}

async fn export_backup(State(app): Shared) -> Result<impl IntoResponse, Error> {
    let db = app.db.lock().await;
    let bytes = backup_to_download(&db).map_err(|e| {
        eprintln!("backup: {e}");
        Error(StatusCode::INTERNAL_SERVER_ERROR, "The backup couldn't be made. The server log has details.".into())
    })?;
    let name = format!("attachment; filename=\"meals-backup-{}.db\"", singapore_day(&db)?);
    Ok(([(header::CONTENT_TYPE, "application/octet-stream".to_owned()), (header::CONTENT_DISPOSITION, name)], bytes))
}

/// One attempt at a time, and a wrong one costs a second, so passwords can't be guessed quickly.
async fn password_is_right(app: &App, password: &str) -> bool {
    let _turn = app.login.lock().await;
    let wanted = app.settings().password;
    let right = !wanted.is_empty() && password == wanted;
    if !right {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    right
}

fn save_setting(db: &Connection, name: &str, value: &str) -> rusqlite::Result<usize> {
    db.execute("INSERT OR REPLACE INTO settings (name, value) VALUES (?, ?)", [name, value])
}

fn new_session(db: &Connection) -> rusqlite::Result<String> {
    db.query_row("SELECT hex(randomblob(32))", [], |r| r.get(0))
}

fn session_cookie(app: &App, headers: &HeaderMap) -> [(header::HeaderName, String); 1] {
    let secure = headers.get("x-forwarded-proto").is_some_and(|p| p == "https");
    let cookie = format!(
        "session={}; Path=/; HttpOnly; SameSite=Strict; Max-Age=31536000{}",
        app.settings().session,
        if secure { "; Secure" } else { "" }
    );
    [(header::SET_COOKIE, cookie)]
}

async fn first_time(State(app): Shared) -> Json<Value> {
    Json(json!({ "first_time": app.settings().password.is_empty() }))
}

/// On a new install, the first password entered becomes the app's password.
async fn set_first_password(app: &App, password: &str) -> Result<bool, Error> {
    let db = app.db.lock().await; // two first visitors take turns, and only one wins
    if !app.settings().password.is_empty() {
        return Ok(false);
    }
    if password.chars().count() < 10 {
        return Err(Error(StatusCode::BAD_REQUEST, "Use at least 10 characters.".into()));
    }
    save_setting(&db, "APP_PASSWORD", password)?;
    app.settings.write().unwrap().password = password.into();
    Ok(true)
}

async fn login(State(app): Shared, headers: HeaderMap, Json(body): Json<Login>) -> Result<impl IntoResponse, Error> {
    if !set_first_password(&app, &body.password).await? && !password_is_right(&app, &body.password).await {
        return Err(Error(StatusCode::UNAUTHORIZED, "That password isn't right.".into()));
    }
    Ok((session_cookie(&app, &headers), StatusCode::NO_CONTENT))
}

/// The page learns whether a key is saved, never the key itself.
async fn show_settings(State(app): Shared) -> Result<Json<Value>, Error> {
    let s = app.settings();
    let db = app.db.lock().await;
    let folder = backup_folder(&db);
    Ok(Json(json!({
        "backup_every": backup_every(&db)?,
        "meal_times": meal_times(&db)?,
        "lean": setting_or(&db, "LEAN", "75")?,
        "dishes": dish_list(&app, &db)?.lines().count(),
        "last_backup": backup_days(&folder).ok().and_then(|days| days.last().cloned()),
        "ai_key": !s.ai_key.is_empty(),
        "ai_model": s.ai_model,
        "telegram_token": !s.telegram_token.is_empty(),
        "telegram_user": s.telegram_user.map(|id| id.to_string()).unwrap_or_default(),
    })))
}

async fn save_settings(State(app): Shared, headers: HeaderMap, Json(new): Json<NewSettings>) -> Result<impl IntoResponse, Error> {
    if !password_is_right(&app, &new.current_password).await {
        return Err(Error(StatusCode::FORBIDDEN, "Your current password isn't right. Nothing was changed.".into()));
    }
    let bad = |text: &str| Error(StatusCode::BAD_REQUEST, format!("{text} Nothing was changed."));
    let plain = |s: &str| s.chars().all(|c| c.is_ascii_graphic());
    let [key, model, token, user] = [&new.ai_key, &new.ai_model, &new.telegram_token, &new.telegram_user].map(|s| s.trim());

    let old = app.settings().telegram_token;
    let token = if new.telegram_off { String::new() } else if token.is_empty() { old.clone() } else { token.to_owned() };
    if !token.is_empty() && token != old {
        // The token becomes part of a web address, so only its real characters are allowed.
        let valid = |(id, secret): (&str, &str)| {
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
                && !secret.is_empty() && secret.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        if !token.split_once(':').is_some_and(valid) {
            return Err(bad("That isn't a bot token. Copy the whole line from @BotFather, like 123456789:AbC..."));
        }
        let (bot, token) = (telegram::Bot::new(app.clone()), token.clone());
        tokio::task::spawn_blocking(move || bot.check(token))
            .await
            .map_err(|e| Error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| bad(&format!("The bot token didn't work. {e}.")))?;
    }

    let mut db = app.db.lock().await; // held to the end, so two saves can't mix
    let mut s = app.settings();
    let mut changes = Vec::new();
    if !new.app_password.is_empty() && new.app_password != s.password {
        if new.app_password.chars().count() < 10 {
            return Err(bad("The new app password needs at least 10 characters."));
        }
        s.password = new.app_password;
        s.session = new_session(&db)?; // signs out every other device
        changes.push(("APP_PASSWORD", s.password.clone()));
    }
    if !key.is_empty() && key != s.ai_key {
        if !key.starts_with("sk-ant-") || !plain(key) {
            return Err(bad("That isn't an Anthropic API key. It starts with sk-ant- and has no spaces."));
        }
        s.ai_key = key.into();
        changes.push(("AI_KEY", key.into()));
    }
    if model != s.ai_model {
        if model.is_empty() || !plain(model) {
            return Err(bad("Enter a model name such as claude-haiku-5-5."));
        }
        s.ai_model = model.into();
        changes.push(("AI_MODEL", model.into()));
    }
    if token != s.telegram_token {
        s.telegram_token = token.clone();
        changes.push(("TELEGRAM_TOKEN", token));
    }
    let id = if user.is_empty() { None } else { Some(user.parse().ok().filter(|id| *id > 0).ok_or_else(|| bad("Your Telegram ID is a number, not a name."))?) };
    if id != s.telegram_user {
        s.telegram_user = id;
        changes.push(("TELEGRAM_USER", user.into()));
    }
    if !["7", "14"].contains(&new.backup_every.as_str()) {
        return Err(bad("Choose how often to back up."));
    }
    changes.push(("BACKUP_EVERY", new.backup_every));
    if !meal_times_are_valid(&new.meal_times) {
        return Err(bad("Meal times can't overlap, and each needs a different start and end."));
    }
    changes.push(("MEAL_TIMES", new.meal_times.join(" ")));
    let lean = new.lean.parse::<u8>().ok().filter(|percent| *percent <= 100).ok_or_else(|| bad("Choose an estimate between 0% and 100%."))?;
    changes.push(("LEAN", lean.to_string()));

    let all = db.transaction()?;
    for (name, value) in changes {
        save_setting(&all, name, &value)?;
    }
    all.commit()?;
    *app.settings.write().unwrap() = s;
    Ok((session_cookie(&app, &headers), StatusCode::NO_CONTENT))
}

/// Every /api/ address needs a session except signing in, so a new route is private by default.
async fn require_login(State(app): Shared, req: Request, next: Next) -> Result<Response, Error> {
    let path = req.uri().path();
    if !path.starts_with("/api/") || path == "/api/login" {
        return Ok(next.run(req).await);
    }
    let wanted = format!("session={}", app.settings().session);
    let ok = req
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|c| c.to_str().ok())
        .any(|c| c.split("; ").any(|part| part == wanted));
    if !ok {
        return Err(Error(StatusCode::UNAUTHORIZED, "Please sign in.".into()));
    }
    Ok(next.run(req).await)
}

async fn list(State(app): Shared, Query(range): Query<Range>) -> Result<Json<Value>, Error> {
    let db = app.db.lock().await;
    let mut query = db.prepare(
        "SELECT id, day, category, food, portion, kcal, protein, carbs, fat, photo FROM meals WHERE day = ? ORDER BY id",
    )?;
    let mut meals = query
        .query_map([&range.day], read_meal)?
        .collect::<Result<Vec<_>, _>>()?;
    for meal in &mut meals {
        meal.items = read_items(&db, meal.id)?;
    }
    let mut query = db.prepare("SELECT day, sum(kcal) FROM meals WHERE day BETWEEN ? AND ? GROUP BY day")?;
    let days = query
        .query_map([&range.from, &range.to], |r| Ok((r.get::<_, String>(0)?, json!(r.get::<_, f64>(1)?))))?
        .collect::<Result<serde_json::Map<_, _>, _>>()?;
    let goal = daily_goal(&db)?.map(|(goal, _)| goal);
    Ok(Json(json!({ "meals": meals, "days": days, "goal": goal, "meal_times": meal_times(&db)? })))
}

fn read_meal(r: &Row) -> rusqlite::Result<Meal> {
    Ok(Meal {
        id: r.get("id")?,
        day: r.get("day")?,
        category: r.get("category")?,
        food: r.get("food")?,
        portion: r.get("portion")?,
        kcal: r.get("kcal")?,
        protein: r.get("protein")?,
        carbs: r.get("carbs")?,
        fat: r.get("fat")?,
        photo: r.get("photo")?,
        items: vec![],
    })
}

fn insert_meal(db: &Connection, m: &Meal) -> rusqlite::Result<i64> {
    db.execute(
        "INSERT INTO meals (day, category, food, portion, kcal, protein, carbs, fat, photo) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![m.day, m.category, m.food, m.portion, m.kcal, m.protein, m.carbs, m.fat, m.photo],
    )?;
    let id = db.last_insert_rowid();
    save_items(db, id, &m.items)?;
    Ok(id)
}

fn save_items(db: &Connection, meal: i64, items: &[Item]) -> rusqlite::Result<()> {
    db.execute("DELETE FROM breakdowns WHERE meal = ?", [meal])?;
    if !items.is_empty() {
        db.execute("INSERT INTO breakdowns (meal, items) VALUES (?, ?)", params![meal, json!(items).to_string()])?;
    }
    Ok(())
}

fn read_items(db: &Connection, meal: i64) -> rusqlite::Result<Vec<Item>> {
    let items: Option<String> = db.query_row("SELECT items FROM breakdowns WHERE meal = ?", [meal], |r| r.get(0)).optional()?;
    let mut items: Vec<Value> = items.and_then(|items| serde_json::from_str(&items).ok()).unwrap_or_default();
    for item in &mut items {
        // One version saved the calories of one unit and a count.
        if let (Some(count), Some(kcal)) = (item["count"].as_f64(), item["kcal"].as_f64())
            && count != 1.0
        {
            item["kcal"] = json!(kcal * count);
            item["amount"] = json!(format!("{} × {}", (count * 100.0).round() / 100.0, item["amount"].as_str().unwrap_or_default()));
        }
    }
    Ok(serde_json::from_value(items.into()).unwrap_or_default())
}

/// Makes the parts add up to the meal's calories. The AI's own sum can be a little off.
fn fit_items(items: &mut Vec<Item>, kcal: f64) {
    items.retain(|i| !i.name.trim().is_empty() && i.kcal >= 0.0);
    items.truncate(25); // a Telegram message has a size limit
    let sum: f64 = items.iter().map(|i| i.kcal).sum();
    if sum == 0.0 && kcal > 0.0 {
        items.clear();
    }
    for item in items {
        item.name = item.name.trim().chars().take(60).collect();
        item.amount = item.amount.trim().chars().take(40).collect();
        if sum > 0.0 {
            item.kcal *= kcal / sum;
        }
    }
}

fn update_meal(db: &Connection, id: i64, m: &Meal) -> rusqlite::Result<usize> {
    db.execute(
        "UPDATE meals SET day = ?, category = ?, food = ?, portion = ?, kcal = ?, protein = ?, carbs = ?, fat = ?, photo = ? WHERE id = ?",
        params![m.day, m.category, m.food, m.portion, m.kcal, m.protein, m.carbs, m.fat, m.photo, id],
    )
}

async fn add(State(app): Shared, Json(mut m): Json<Meal>) -> Result<StatusCode, Error> {
    fit_items(&mut m.items, m.kcal);
    let mut db = app.db.lock().await;
    let both = db.transaction()?;
    insert_meal(&both, &m)?;
    both.commit()?;
    Ok(StatusCode::CREATED)
}

async fn update(State(app): Shared, Path(id): Path<i64>, Json(m): Json<Meal>) -> Result<StatusCode, Error> {
    let changed = update_meal(&*app.db.lock().await, id, &m)?;
    Ok(if changed == 1 { StatusCode::NO_CONTENT } else { StatusCode::NOT_FOUND })
}

async fn remove(State(app): Shared, Path(id): Path<i64>) -> Result<StatusCode, Error> {
    app.db.lock().await.execute("DELETE FROM meals WHERE id = ?", [id])?;
    Ok(StatusCode::NO_CONTENT)
}

/// Reads the model's reply, which may be wrapped in a code fence or extra words.
fn parse_estimate(reply: &str) -> Option<Estimate> {
    let json = reply.get(reply.find('{')?..=reply.rfind('}')?)?;
    serde_json::from_str(json).ok()
}

/// US dollars per million tokens in and out: the user's own price, else the one known here, else nothing.
fn model_price(db: &Connection, model: &str) -> rusqlite::Result<Option<(f64, f64)>> {
    let own = db.query_row("SELECT input, output FROM prices WHERE model = ?", [model], |r| Ok((r.get(0)?, r.get(1)?)));
    // Anthropic's prices in December 2026. The user can change them on the AI usage page.
    Ok(own.optional()?.or(match model {
        "claude-haiku-5-5" => Some((0.1, 0.5)),
        "claude-haiku-4-5" => Some((1.0, 5.0)),
        "claude-sonnet-5" | "claude-sonnet-5-5" | "claude-sonnet-5-6" => Some((2.0, 10.0)),
        "claude-opus-5-5" | "claude-opus-5-6" => Some((4.0, 20.0)),
        _ => None,
    }))
}

fn record_scan(db: &Connection, model: &str, input: i64, output: i64) -> rusqlite::Result<()> {
    let cost = model_price(db, model)?.map(|(i, o)| (input as f64 * i + output as f64 * o) / 1e6);
    db.execute("INSERT INTO scans (model, input, output, cost) VALUES (?, ?, ?, ?)", params![model, input, output, cost])?;
    Ok(())
}

/// Later scans use the new price, and so do earlier ones that had none. Other past costs stay as they were.
fn set_price(db: &mut Connection, price: &Price) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    tx.execute("INSERT OR REPLACE INTO prices VALUES (?, ?, ?)", params![price.model, price.input, price.output])?;
    tx.execute(
        "UPDATE scans SET cost = (input * ?2 + output * ?3) / 1e6 WHERE model = ?1 AND cost IS NULL",
        params![price.model, price.input, price.output],
    )?;
    tx.commit()
}

/// Scans, tokens and cost for today, this month and all time, by Singapore time, then each model with its price.
fn read_usage(db: &Connection, current: &str) -> rusqlite::Result<Value> {
    let since = |start: &str| {
        db.query_row(
            &format!("SELECT count(*), ifnull(sum(input), 0), ifnull(sum(output), 0), total(cost), count(*) - count(cost) FROM scans WHERE at >= {start}"),
            [],
            |r| {
                Ok(json!({ "scans": r.get::<_, i64>(0)?, "input": r.get::<_, i64>(1)?, "output": r.get::<_, i64>(2)?,
                    "cost": r.get::<_, f64>(3)?, "unpriced": r.get::<_, i64>(4)? }))
            },
        )
    };
    let mut models = Vec::new();
    let mut find = db.prepare("SELECT model, count(at), total(cost) FROM (SELECT model, at, cost FROM scans UNION ALL SELECT ?1, NULL, NULL) GROUP BY model ORDER BY model = ?1 DESC, max(at) DESC")?;
    let mut rows = find.query([current])?;
    while let Some(r) = rows.next()? {
        let model: String = r.get(0)?;
        let price = model_price(db, &model)?;
        models.push(json!({ "scans": r.get::<_, i64>(1)?, "cost": r.get::<_, f64>(2)?, "price": price, "current": model == current, "model": model }));
    }
    Ok(json!({
        "models": models,
        "today": since("unixepoch('now', '+8 hours', 'start of day', '-8 hours')")?,
        "month": since("unixepoch('now', '+8 hours', 'start of month', '-8 hours')")?,
        "all": since("0")?
    }))
}

async fn usage(State(app): Shared) -> Result<Json<Value>, Error> {
    Ok(Json(read_usage(&*app.db.lock().await, &app.settings().ai_model)?))
}

async fn save_price(State(app): Shared, Json(price): Json<Price>) -> Result<StatusCode, Error> {
    set_price(&mut *app.db.lock().await, &price)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Estimates a meal from its photo, or from the note alone if there is no photo.
fn ask_ai(app: &App, scan: &Scan) -> Result<Estimate, String> {
    let dishes = dish_list(app, &app.db.blocking_lock()).map_err(|e| Error::from(e).1)?;
    let (prompt, content, nothing) = if scan.photo.is_empty() {
        let content = json!(format!("The user typed: {}", scan.note));
        (TEXT_PROMPT, content, "I didn't find any food or drink in that, so nothing was logged. Type what you had, such as \"2 slices of toast for breakfast\". To correct a meal, tap Edit under it.")
    } else {
        let content = json!([
            { "type": "image", "source": {
                "type": "base64", "media_type": "image/jpeg", "data": scan.photo.trim_start_matches(JPEG)
            }},
            { "type": "text", "text": format!("Note from the user: {}", if scan.note.is_empty() { "none" } else { &scan.note }) }
        ]);
        (PROMPT, content, "No food found in that photo. Try another, or enter the meal yourself.")
    };
    let system = format!("{prompt} {RULES}\n\nRecent days: {}\n\nReference dishes:\n{dishes}", if scan.days.is_empty() { "not known" } else { &scan.days });
    let mut found = estimate(app, system, content)?.ok_or(nothing)?;
    let percent = setting_or(&app.db.blocking_lock(), "LEAN", "75").map_err(|e| Error::from(e).1)?;
    lean(&mut found, percent.parse().unwrap_or(75.0));
    Ok(found)
}

/// Moves an estimate to where the user wants it in its likely range: 0 is the lowest, 100 the highest.
/// Exact numbers, from a label or the user, have no range.
fn lean(found: &mut Estimate, percent: f64) {
    let (low, high) = (found.kcal_low, found.kcal_high);
    if found.kcal <= 0.0 || low >= high || !(low..=high).contains(&found.kcal) {
        return;
    }
    let target = (low + percent / 100.0 * (high - low)).round();
    let by = target / found.kcal;
    found.kcal = target;
    for n in [&mut found.protein, &mut found.carbs, &mut found.fat].into_iter().chain(found.items.iter_mut().map(|i| &mut i.kcal)) {
        *n *= by;
    }
}

/// Corrects a saved meal from what the user typed. Nothing if they didn't ask for a change.
fn ask_ai_to_edit(app: &App, meal: &Meal, items: &[Item], words: &str) -> Result<Option<Estimate>, String> {
    let percent = setting_or(&app.db.blocking_lock(), "LEAN", "75").map_err(|e| Error::from(e).1)?;
    let dishes = dish_list(app, &app.db.blocking_lock()).map_err(|e| Error::from(e).1)?;
    let system = format!(
        "{EDIT_PROMPT} If you have to estimate something, choose the number {percent}% of the way up its realistic range.\n\nReference dishes:\n{dishes}"
    );
    let now = json!({ "food": meal.food, "portion": meal.portion, "kcal": meal.kcal, "protein": meal.protein, "carbs": meal.carbs, "fat": meal.fat, "items": items });
    estimate(app, system, json!(format!("Saved meal: {now}\nThe user says: {words}")))
}

/// One paid request. Nothing if the AI answered that there is no food.
fn estimate(app: &App, system: String, content: Value) -> Result<Option<Estimate>, String> {
    let settings = app.settings();
    if settings.ai_key.is_empty() {
        return Err("Estimates need an Anthropic API key. Add it in Settings.".into());
    }
    let text = json!({ "type": "string" });
    let number = json!({ "type": "number" });
    let fields = json!({
        "food": text, "portion": text, "kcal": number, "kcal_low": number, "kcal_high": number,
        "protein": number, "carbs": number, "fat": number, "matched": text, "assumptions": text, "meal": text, "eaten_on": text,
        "items": { "type": "array", "items": {
            "type": "object", "properties": { "name": text, "amount": text, "kcal": number },
            "required": ["name", "amount", "kcal"], "additionalProperties": false
        }}
    });
    let required: Vec<_> = fields.as_object().unwrap().keys().collect();
    let body = json!({
        "model": settings.ai_model,
        "max_tokens": 8000,
        "output_config": { "format": { "type": "json_schema", "schema": {
            "type": "object", "properties": fields, "required": required, "additionalProperties": false
        }}},
        "system": system,
        "messages": [{ "role": "user", "content": content }]
    });
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(90)))
        .http_status_as_error(false)
        .build()
        .into();
    let mut res = agent
        .post(&app.ai_url)
        .header("x-api-key", &settings.ai_key)
        .header("anthropic-version", "2026-10-21")
        .send_json(&body)
        .map_err(|e| format!("Couldn't reach the AI service: {e}"))?;
    let status = res.status().as_u16();
    let reply = res.body_mut().read_to_string().map_err(|e| format!("The AI service stopped replying: {e}"))?;
    if status != 200 {
        eprintln!("AI service returned {status}: {reply}");
        return Err(match status {
            401 | 403 => "The AI service rejected the API key. Check it in Settings.".into(),
            402 => "The AI account is out of credit.".into(),
            429 => "The AI service is busy. Try again in a minute.".into(),
            _ => format!("The AI service returned error {status}. The server log has details."),
        });
    }
    let reply: Value = serde_json::from_str(&reply).unwrap_or_default();
    // Recorded before reading the answer: a photo with no food in it is billed too.
    let tokens = |name: &str| reply["usage"][name].as_i64().unwrap_or(0);
    let (input, output) = (tokens("input_tokens"), tokens("output_tokens"));
    println!("scan used {input} input and {output} output tokens");
    if let Err(e) = record_scan(&app.db.blocking_lock(), &settings.ai_model, input, output) {
        eprintln!("couldn't record the scan's cost: {e}");
    }
    let blocks = reply["content"].as_array().map(Vec::as_slice).unwrap_or_default();
    let content = blocks.iter().find_map(|b| b["text"].as_str()).unwrap_or_default();
    let Some(mut found) = parse_estimate(content) else {
        eprintln!("unreadable AI reply: {reply}");
        return Err("The AI's answer couldn't be read. Try again, or enter the meal yourself.".into());
    };
    if found.food.trim().is_empty() {
        return Ok(None);
    }
    // The AI can write more than the database accepts.
    found.food = found.food.chars().take(200).collect();
    found.portion = found.portion.chars().take(200).collect();
    fit_items(&mut found.items, found.kcal);
    Ok(Some(found))
}

async fn scan(State(app): Shared, Json(scan): Json<Scan>) -> Result<Json<Estimate>, Error> {
    if !scan.photo.starts_with(JPEG) {
        return Err(Error(StatusCode::BAD_REQUEST, "That isn't a photo the scanner can read.".into()));
    }
    let estimate = tokio::task::spawn_blocking(move || ask_ai(&app, &scan))
        .await
        .map_err(|e| Error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| Error(StatusCode::BAD_GATEWAY, e))?;
    Ok(Json(estimate))
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; img-src 'self' data: blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'".parse().unwrap(),
    );
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    res
}

fn file(kind: &'static str, body: &'static str) -> axum::routing::MethodRouter<Arc<App>> {
    get(move || async move { ([(header::CONTENT_TYPE, kind)], body) })
}

fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/api/meals", get(list).post(add))
        .route("/api/meals/{id}", put(update).delete(remove))
        .route("/api/scan", post(scan))
        .route("/api/me", get(me).put(save_me))
        .route("/api/weights", put(save_weight))
        .route("/api/weights/{day}", delete(remove_weight))
        .route("/api/export/meals.csv", get(export_meals))
        .route("/api/export/weight.csv", get(export_weights))
        .route("/api/export/dishes.csv", get(export_dishes))
        .route("/api/export/backup", get(export_backup))
        .route("/api/dishes", put(save_dishes))
        .route("/api/usage", get(usage).put(save_price))
        .route("/api/settings", get(show_settings).put(save_settings))
        .route("/api/login", get(first_time).post(login))
        .route("/", file("text/html; charset=utf-8", include_str!("../web/index.html")))
        .route("/app.js", file("text/javascript; charset=utf-8", include_str!("../web/app.js")))
        .route("/style.css", file("text/css; charset=utf-8", include_str!("../web/style.css")))
        .route("/icon.svg", file("image/svg+xml", include_str!("../web/icon.svg")))
        .layer(middleware::from_fn_with_state(app.clone(), require_login))
        .layer(middleware::from_fn(security_headers))
        .with_state(app)
}

#[tokio::main]
async fn main() {
    let var = |name: &str, default: &str| env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.into());
    let db = open_db(&var("DB_PATH", "meals.db")).expect("open the database");
    if env::args().nth(1).as_deref() == Some("reset-password") {
        let password = new_session(&db).expect("make a password")[..16].to_lowercase();
        save_setting(&db, "APP_PASSWORD", &password).expect("save the password");
        println!("New password: {password}\nRestart the app, sign in with it, then change it in Settings.");
        return;
    }
    if env::args().nth(1).as_deref() == Some("restore") {
        let file = env::args().nth(2).expect("name the backup file: restore <file>");
        let before = restore(db, &file).expect("restore the backup");
        println!("Restored. What was there before is in {}.\nStart the app again.", before.display());
        return;
    }
    let setting = |name: &str| {
        let find = || db.query_row("SELECT value FROM settings WHERE name = ?", [name], |r| r.get::<_, String>(0)).optional();
        find().expect("read the settings").unwrap_or_default()
    };
    let settings = Settings {
        // shortcut: one session token per run, so a restart signs everyone out; store sessions if that gets annoying.
        session: new_session(&db).expect("make a session token"),
        password: setting("APP_PASSWORD"),
        ai_key: setting("AI_KEY"),
        ai_model: Some(setting("AI_MODEL")).filter(|m| !m.is_empty()).unwrap_or_else(|| "claude-haiku-5-5".into()),
        telegram_token: setting("TELEGRAM_TOKEN"),
        telegram_user: setting("TELEGRAM_USER").trim().parse().ok(),
    };
    // A dishes.txt beside the database replaces the built-in list.
    let own_dishes = fs::read_to_string(backup_folder(&db).with_file_name("dishes.txt"));
    let app = Arc::new(App {
        db: Mutex::new(db),
        dishes: own_dishes.unwrap_or_else(|_| DISHES.into()),
        login: Mutex::new(()),
        ai_url: var("AI_URL", "https://api.anthropic.com/v1/messages"),
        telegram_url: var("TELEGRAM_URL", "https://api.telegram.org"),
        settings: RwLock::new(settings),
    });
    let bot = telegram::Bot::new(app.clone());
    std::thread::spawn(move || bot.run());
    let backed_up = app.clone();
    std::thread::spawn(move || {
        loop {
            if let Err(e) = backup_if_due(&backed_up.db.blocking_lock()) {
                eprintln!("couldn't make the automatic backup: {e}");
            }
            std::thread::sleep(Duration::from_secs(3600));
        }
    });
    let listener = tokio::net::TcpListener::bind(var("BIND", "0.0.0.0:28417")).await.expect("open the port");
    println!("Listening on {}", listener.local_addr().unwrap());
    axum::serve(listener, router(app)).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn test_app(ai_url: String) -> App {
        App {
            db: Mutex::new(open_db(":memory:").unwrap()),
            dishes: DISHES.into(),
            login: Mutex::new(()),
            ai_url,
            telegram_url: String::new(),
            settings: RwLock::new(Settings {
                session: "secret".into(),
                password: "test-password".into(),
                ai_key: "test-key".into(),
                ai_model: "test-model".into(),
                telegram_token: String::new(),
                telegram_user: None,
            }),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn scan_sends_the_photo_and_reads_the_reply() {
        // Stands in for the Anthropic API: checks the request, then answers like the real one.
        async fn ai(headers: HeaderMap, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
            if headers["x-api-key"] != "test-key" {
                return (StatusCode::UNAUTHORIZED, Json(json!({})));
            }
            assert!(headers.contains_key("anthropic-version"));
            assert_eq!(body["model"], "test-model");
            assert_eq!(body["output_config"]["format"]["type"], "json_schema");
            let system = body["system"].as_str().unwrap();
            assert!(system.contains("Kaya toast") && !system.contains("My usual laksa"), "past meals would pull new estimates along");
            let content = &body["messages"][0]["content"];
            assert_eq!(content[0]["source"], json!({ "type": "base64", "media_type": "image/jpeg", "data": "abcd" }));
            assert_eq!(content[1]["text"], "Note from the user: ate half");
            let estimate = json!({
                "food": "Laksa", "portion": "Half a bowl", "kcal": 300, "kcal_low": 200, "kcal_high": 400,
                "protein": 9, "carbs": 30, "fat": 16, "matched": "laksa ", "assumptions": "",
                "items": [{ "name": "Noodles", "amount": "1 bowl", "kcal": 200 }, { "name": "Prawns", "amount": "3", "kcal": 100 }]
            });
            let blocks = json!([{ "type": "thinking", "thinking": "" }, { "type": "text", "text": estimate.to_string() }]);
            (StatusCode::OK, Json(json!({ "content": blocks, "usage": { "input_tokens": 21_000, "output_tokens": 500 } })))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = test_app(format!("http://{}", listener.local_addr().unwrap()));
        tokio::spawn(async { axum::serve(listener, Router::new().route("/", post(ai))).await });
        tokio::task::spawn_blocking(move || {
            let scan = Scan { photo: format!("{JPEG}abcd"), note: "ate half".into(), days: String::new() };
            app.db.blocking_lock().execute("INSERT INTO meals VALUES (1, '2026-12-24', 'Lunch', 'My usual laksa', '', 350, 0, 0, 0, '')", []).unwrap();
            let found = ask_ai(&app, &scan).unwrap();
            assert_eq!((found.food.as_str(), found.kcal, found.protein), ("Laksa", 350.0, 10.5), "three quarters of the way up the range");
            assert_eq!(found.items.iter().map(|i| i.kcal.round()).collect::<Vec<_>>(), [233.0, 117.0]);
            save_setting(&app.db.blocking_lock(), "DISHES", "food,portion,kcal\nKaya toast from my own list,1 set,300").unwrap();
            save_setting(&app.db.blocking_lock(), "LEAN", "0").unwrap();
            assert_eq!(ask_ai(&app, &scan).unwrap().kcal, 200.0, "the slider also works for a matched dish");
            app.settings.write().unwrap().ai_key = "wrong".into();
            assert!(ask_ai(&app, &scan).err().unwrap().contains("rejected the API key"));
            let used = read_usage(&app.db.blocking_lock(), "test-model").unwrap();
            assert_eq!(used["today"], json!({ "scans": 2, "input": 42_000, "output": 1000, "cost": 0.0, "unpriced": 2 }), "a refused scan isn't billed");
        })
        .await
        .unwrap();
    }

    #[test]
    fn usage_adds_up_by_singapore_day_and_month() {
        let db = open_db(":memory:").unwrap();
        let add = |at: &str| db.execute(&format!("INSERT INTO scans VALUES ({at}, 'm', 10, 1, 0.5)"), []).unwrap();
        add("unixepoch('now', '+8 hours', 'start of day', '-8 hours')");
        add("unixepoch('now', '+8 hours', 'start of month', '-8 hours') - 1");
        let used = read_usage(&db, "m").unwrap();
        let counts = ["today", "month", "all"].map(|when| used[when]["scans"].as_i64().unwrap());
        assert_eq!((counts, &used["all"]["cost"], &used["all"]["input"]), ([1, 1, 2], &json!(1.0), &json!(20)));
    }

    #[test]
    fn backups_follow_the_schedule_and_can_be_restored() {
        let folder = env::temp_dir().join(format!("calorie-backup-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(folder.join("backups")).unwrap();
        let path = folder.join("meals.db").to_str().unwrap().to_owned();
        let db = open_db(&path).unwrap();
        let eat = |food: &str| db.execute("INSERT INTO meals VALUES (NULL, '2026-12-22', 'Lunch', ?, '', 590, 0, 0, 0, '')", [food]).unwrap();
        eat("Laksa");
        save_setting(&db, "AI_KEY", "sk-ant-secret").unwrap();
        save_setting(&db, "AI_MODEL", "a-model").unwrap();

        for month in 1..=3 {
            fs::write(folder.join(format!("backups/meals-2020-0{month}-05.db")), "old").unwrap();
        }
        fs::write(folder.join("backups/mine.db"), "not ours").unwrap();
        backup_if_due(&db).unwrap();
        let days = || backup_days(&folder.join("backups")).unwrap();
        let ago = |n: i64| db.query_row("SELECT date('now', '+8 hours', '-' || ? || ' days')", [n], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(days(), ["2020-03-05".into(), ago(0)]);
        let age = |from: i64, to: i64| fs::rename(folder.join(format!("backups/meals-{}.db", ago(from))), folder.join(format!("backups/meals-{}.db", ago(to)))).unwrap();
        age(0, 6);
        backup_if_due(&db).unwrap();
        assert_eq!(days(), ["2020-03-05".into(), ago(6)], "weekly unless chosen otherwise");
        age(6, 13);
        save_setting(&db, "BACKUP_EVERY", "14").unwrap();
        backup_if_due(&db).unwrap();
        assert_eq!(days(), ["2020-03-05".into(), ago(13)]);
        save_setting(&db, "BACKUP_EVERY", "7").unwrap();
        backup_if_due(&db).unwrap();
        assert_eq!(days(), [ago(13), ago(0)]);
        assert!(folder.join("backups/mine.db").exists());

        let bytes = backup_to_download(&db).unwrap();
        assert!(!bytes.windows(13).any(|w| w == b"sk-ant-secret"), "no keys in a download");
        assert!(!folder.join("backups/download.db").exists());
        let file = folder.join("downloaded.db").to_str().unwrap().to_owned();
        fs::write(&file, bytes).unwrap();

        eat("Eaten after the backup");
        fs::write(folder.join("bad.db"), "not a database").unwrap();
        assert!(restore(open_db(&path).unwrap(), folder.join("bad.db").to_str().unwrap()).is_err());
        let foods = |path: &str| {
            let db = open_db(path).unwrap();
            db.query_row("SELECT group_concat(food), (SELECT group_concat(value) FROM settings) FROM meals", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap()
        };
        assert_eq!(foods(&path).0, "Laksa,Eaten after the backup", "a bad file changes nothing");
        drop(db);
        let before = restore(open_db(&path).unwrap(), &file).unwrap();
        assert_eq!(foods(&path), ("Laksa".into(), "a-model,7".into()));
        assert_eq!(foods(before.to_str().unwrap()).0, "Laksa,Eaten after the backup");
        restore(open_db(&path).unwrap(), before.to_str().unwrap()).unwrap();
        assert_eq!(foods(&path).0, "Laksa,Eaten after the backup", "a restore can be undone");
        assert_eq!(foods(before.to_str().unwrap()).0, "Laksa");
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn any_model_can_be_given_a_price() {
        let mut db = open_db(":memory:").unwrap();
        let cost = |db: &Connection| (read_usage(db, "in-use").unwrap()["all"]["cost"].as_f64().unwrap() * 1e7).round() / 1e7;
        record_scan(&db, "claude-haiku-5-5", 21_447, 513).unwrap();
        assert_eq!(cost(&db), 0.0024012);
        record_scan(&db, "something-new", 1_000_000, 100_000).unwrap();
        assert_eq!(cost(&db), 0.0024012, "no price yet");

        let price = |model: &str, input, output| Price { model: model.into(), input, output };
        set_price(&mut db, &price("something-new", 3.0, 15.0)).unwrap();
        assert_eq!(cost(&db), 4.5024012, "earlier scans get the first price");
        set_price(&mut db, &price("something-new", 1.0, 0.0)).unwrap();
        assert_eq!(cost(&db), 4.5024012, "a price change leaves the past alone");
        record_scan(&db, "something-new", 1_000_000, 100_000).unwrap();
        assert_eq!(cost(&db), 5.5024012);
        assert!(set_price(&mut db, &price("something-new", -1.0, 0.0)).is_err());

        let models = read_usage(&db, "in-use").unwrap()["models"].clone();
        assert_eq!(models.as_array().unwrap().len(), 3);
        assert_eq!(models[0], json!({ "model": "in-use", "scans": 0, "cost": 0.0, "price": null, "current": true }));
    }

    #[test]
    fn reads_fenced_replies_and_rejects_incomplete_ones() {
        let good = r#"{"food":"Laksa","portion":"1 bowl","kcal":590,"kcal_low":450,"kcal_high":740,"protein":17,"carbs":58,"fat":32,"matched":"","assumptions":""}"#;
        assert_eq!(parse_estimate(&format!("Sure!\n```json\n{good}\n```")).unwrap().kcal, 590.0);
        assert!(parse_estimate(r#"{"food":"Laksa"}"#).is_none());
        assert!(parse_estimate("} no {").is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_api_address_needs_a_login() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = test_app(String::new());
        app.telegram_url = format!("http://{}", listener.local_addr().unwrap());
        let get_me = |Path(bot): Path<String>| async move { Json(json!({ "ok": bot == "bot12:aB-_", "description": "Unauthorized" })) };
        tokio::spawn(async move { axum::serve(listener, Router::new().route("/{bot}/getMe", post(get_me))).await });
        let app = Arc::new(app);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = router(app.clone());
        tokio::spawn(async move { axum::serve(listener, server).await });
        tokio::task::spawn_blocking(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            let get = |path: &str, cookie: &str| {
                agent.get(format!("{url}{path}")).header("Cookie", cookie).call().unwrap().status().as_u16()
            };
            let meals = "/api/meals?day=2026-12-22&from=2026-12-21&to=2026-12-27";
            // The last one stands for a route added later.
            for path in [meals, "/api/meals/1", "/api/scan", "/api/me", "/api/usage", "/api/settings", "/api/dishes", "/api/export/dishes.csv", "/api/export/meals.csv", "/api/export/backup", "/api/not-written-yet"] {
                assert_eq!(get(path, ""), 401, "{path}");
                assert_eq!(get(path, "session=wrong"), 401, "{path}");
            }
            assert_eq!(get("/", ""), 200);

            let login = |password: &str| agent.post(format!("{url}/api/login")).send_json(json!({ "password": password })).unwrap();
            assert_eq!(login("wrong").status().as_u16(), 401);
            let cookie = login("test-password").headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
            assert_eq!(get(meals, &cookie), 200);

            let save = |cookie: &str, changes: Value| {
                let mut body = json!({ "current_password": "test-password", "app_password": "", "ai_key": "", "ai_model": "test-model",
                    "telegram_token": "", "telegram_user": "", "telegram_off": false, "backup_every": "14",
                    "meal_times": ["06:00", "10:00", "11:30", "14:00", "18:00", "21:00"], "lean": "100" });
                body.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
                agent.put(format!("{url}/api/settings")).header("Cookie", cookie).send_json(body).unwrap()
            };
            let good = json!({ "ai_key": " sk-ant-new ", "telegram_token": "12:aB-_", "telegram_user": "7", "app_password": "a new password" });
            assert_eq!(save("", good.clone()).status().as_u16(), 401);
            for (bad, status) in [
                (json!({ "current_password": "wrong", "ai_key": "stolen" }), 403),
                (json!({ "ai_key": "sk-ant-x", "app_password": "short" }), 400),
                (json!({ "ai_key": "sk-ant-two words" }), 400),
                (json!({ "ai_key": "12:aB-_" }), 400),
                (json!({ "ai_key": "sk-ant-x", "telegram_token": "12:typo" }), 400),
                (json!({ "ai_model": "" }), 400),
                (json!({ "ai_key": "sk-ant-x", "backup_every": "0" }), 400),
                (json!({ "ai_key": "sk-ant-x", "lean": "101" }), 400),
                (json!({ "ai_key": "sk-ant-x", "meal_times": ["06:00", "12:00", "11:30", "14:00", "18:00", "21:00"] }), 400),
                (json!({ "telegram_token": "12:a/../b" }), 400),
                (json!({ "ai_key": "sk-ant-x", "telegram_user": "@han" }), 400),
            ] {
                assert_eq!(save(&cookie, bad.clone()).status().as_u16(), status, "{bad}");
            }
            assert_eq!(app.settings().ai_key, "test-key", "a refused save changes nothing");

            let saved = save(&cookie, good);
            let fresh = saved.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
            assert_eq!((get(meals, &cookie), get(meals, &fresh)), (401, 200), "a new password signs out other devices");
            let s = app.settings();
            assert_eq!((s.ai_key.as_str(), s.telegram_token.as_str(), s.telegram_user), ("sk-ant-new", "12:aB-_", Some(7)));
            let shown = agent.get(format!("{url}/api/settings")).header("Cookie", &fresh).call().unwrap().body_mut().read_to_string().unwrap();
            assert!(shown.contains(r#""backup_every":"14""#) && shown.contains(r#""11:30","14:00","18:00""#), "{shown}");
            assert!(!shown.contains("sk-ant") && !shown.contains("aB-_") && !shown.contains("a new password"), "{shown}");
            let off = json!({ "current_password": "a new password", "telegram_off": true, "telegram_user": "7" });
            assert_eq!(save(&fresh, off).status().as_u16(), 204);
            assert_eq!((app.settings().telegram_token, app.settings().ai_key), (String::new(), "sk-ant-new".into()));
        })
        .await
        .unwrap();
    }

    #[test]
    fn breakdowns_add_up_and_never_outlive_a_change() {
        let item = |name: &str, kcal| Item { name: name.into(), amount: "1".into(), kcal };
        let mut items = vec![item("Rice", 200.0), item(" ", 50.0), item("Sausage", 200.0)];
        fit_items(&mut items, 500.0);
        assert_eq!(items.iter().map(|i| (i.name.as_str(), i.kcal)).collect::<Vec<_>>(), [("Rice", 250.0), ("Sausage", 250.0)]);
        let mut water = vec![item("Water", 0.0)];
        fit_items(&mut water, 0.0);
        assert_eq!(water.len(), 1);
        fit_items(&mut water, 100.0);
        assert!(water.is_empty(), "parts with no calories can't explain a meal that has some");

        let db = open_db(":memory:").unwrap();
        db.execute("INSERT INTO meals VALUES (1, '2026-12-23', 'Lunch', 'Rice', '', 500, 0, 0, 0, '')", []).unwrap();
        let left = || read_items(&db, 1).unwrap().len();
        save_items(&db, 1, &items).unwrap();
        db.execute("UPDATE meals SET category = 'Dinner'", []).unwrap();
        assert_eq!(left(), 2);
        db.execute("UPDATE meals SET kcal = 600", []).unwrap();
        assert_eq!(left(), 0);
        save_items(&db, 1, &items).unwrap();
        db.execute(r#"UPDATE breakdowns SET items = '[{"name":"Egg","amount":"1 egg","kcal":45.0,"count":2.0,"source":"guess"}]'"#, []).unwrap();
        let egg = &read_items(&db, 1).unwrap()[0];
        assert_eq!((egg.amount.as_str(), egg.kcal), ("2 × 1 egg", 90.0), "breakdowns from the version with counts");
        db.execute("DELETE FROM meals", []).unwrap();
        assert_eq!(left(), 0);
    }

    #[test]
    fn estimates_lean_unless_the_number_is_known() {
        let at = |percent, low, kcal, high| {
            let mut found = Estimate { food: "Rice".into(), portion: String::new(), kcal, kcal_low: low, kcal_high: high, protein: 0.0, carbs: 0.0, fat: 0.0, matched: String::new(), assumptions: String::new(), meal: String::new(), eaten_on: String::new(), items: vec![] };
            lean(&mut found, percent);
            found.kcal
        };
        assert_eq!([0.0, 50.0, 75.0, 100.0].map(|p| at(p, 750.0, 900.0, 1200.0)), [750.0, 975.0, 1088.0, 1200.0]);
        assert_eq!(at(0.0, 47.5, 47.5, 47.5), 47.5, "a label is exact");
        assert_eq!((at(75.0, 0.0, 0.0, 0.0), at(75.0, 900.0, 500.0, 600.0)), (0.0, 500.0), "odd ranges change nothing");
    }

    #[test]
    fn meal_times_pick_the_meal() {
        let times = |all: &str| <[String; 6]>::try_from(all.split(' ').map(String::from).collect::<Vec<_>>()).unwrap();
        let late = times("06:00 10:00 11:30 14:00 18:00 01:00");
        for (time, meal) in [("06:00", "Breakfast"), ("10:00", "Snack"), ("13:59", "Lunch"), ("16:30", "Snack"), ("18:00", "Dinner"), ("00:30", "Dinner"), ("01:00", "Snack")] {
            assert_eq!(meal_at(&late, time), meal, "{time}");
        }
        assert!(meal_times_are_valid(&late) && meal_times_are_valid(&times("05:00 11:00 11:00 16:00 16:00 22:00")));
        for bad in ["06:00 06:00 11:30 14:00 18:00 21:00", "06:00 12:00 11:30 14:00 18:00 21:00", "06:00 10:00 11:30 14:00 18:00 07:00",
            "06:00 10:00 11:30 14:00 11:30 14:00", "6:00 10:00 11:30 14:00 18:00 21:00", "06:00 10:00 11:30 14:00 18:00 24:00"] {
            assert!(!meal_times_are_valid(&times(bad)), "{bad}");
        }
    }

    #[test]
    fn suggests_a_sensible_goal() {
        let person = |sex: &str, born, height, activity: &str, aim: &str| Profile {
            sex: Some(sex.into()),
            birth_year: Some(born),
            height: Some(height),
            activity: Some(activity.into()),
            aim: Some(aim.into()),
            own_goal: None,
        };
        let goal = |p: &Profile, kg| suggest_goal(p, kg, 2026).map(|(goal, _)| goal);
        // (10 x 70 + 6.25 x 175 - 5 x 30 + 5) x 1.55 = 2555.6
        assert_eq!(goal(&person("male", 1996, 175.0, "moderate", "keep"), 70.0), Some(2560.0));
        assert_eq!(goal(&person("male", 1996, 175.0, "moderate", "lose"), 70.0), Some(2060.0));
        // (10 x 55 + 6.25 x 160 - 5 x 30 - 161) x 1.2 + 300 = 1786.8
        assert_eq!(goal(&person("female", 1996, 160.0, "low", "gain"), 55.0), Some(1790.0));
        assert_eq!(goal(&person("female", 1966, 155.0, "low", "lose"), 50.0), Some(1200.0), "never below the floor");
        // Burns 1052 a day, below the floor, whatever the aim.
        for aim in ["lose", "keep"] {
            assert_eq!(goal(&person("female", 1956, 150.0, "low", aim), 45.0), Some(1200.0), "{aim}");
        }
        let (_, note) = suggest_goal(&person("female", 1956, 150.0, "low", "lose"), 45.0, 2026).unwrap();
        assert!(note.contains("may not lose weight"));
        let thin = |aim| goal(&person("male", 1996, 180.0, "low", aim), 55.0);
        assert_eq!(thin("lose"), thin("keep"), "no deficit when underweight");
        assert_eq!(goal(&person("male", 2012, 160.0, "low", "lose"), 50.0), None, "adults only");
        assert_eq!(goal(&Profile::default(), 70.0), None);
    }

    #[test]
    fn goal_follows_the_latest_weight_unless_the_user_set_one() {
        let db = open_db(":memory:").unwrap();
        assert!(daily_goal(&db).unwrap().is_none());
        db.execute_batch("INSERT INTO profile VALUES (1, 'male', 1990, 175, 'low', 'keep', NULL); INSERT INTO weights VALUES ('2026-12-01', 90)").unwrap();
        let heavy = daily_goal(&db).unwrap().unwrap().0;
        db.execute_batch("INSERT INTO weights VALUES ('2026-12-20', 80)").unwrap();
        assert_eq!(heavy - daily_goal(&db).unwrap().unwrap().0, 120.0);
        db.execute_batch("UPDATE profile SET own_goal = 2000").unwrap();
        assert_eq!(daily_goal(&db).unwrap().unwrap().0, 2000.0);
    }

    #[tokio::test]
    async fn the_first_password_is_set_only_once() {
        let app = test_app(String::new());
        app.settings.write().unwrap().password.clear();
        assert!(!password_is_right(&app, "").await, "an unset password must never let anyone in");
        assert!(set_first_password(&app, "short").await.is_err());
        assert!(set_first_password(&app, "first password").await.ok().unwrap());
        assert!(!set_first_password(&app, "second password").await.ok().unwrap());
        assert!(password_is_right(&app, "first password").await);
    }

    #[test]
    fn dish_lists_come_as_csv_or_text() {
        let csv = "\u{feff}Section,Food,Portion,KCAL\r\nHawker,\"Teh \"\"C\"\",\niced\",1 cup,86.6\r\n,,,\r\nThai,Som tam,1 plate,237\r\n";
        let lines = "Teh \"C\", iced | 1 cup | 87 kcal\nSom tam | 1 plate | 237 kcal";
        assert_eq!(dish_lines(csv).unwrap(), lines);
        assert_eq!(dish_lines(&format!("{lines}\r\n")).unwrap(), lines, "the older text format");
        assert!(dish_lines(DISHES).unwrap().lines().count() > 100, "the built-in list");
        for bad in ["", "food,portion,kcal", "food,kcal\nLaksa,600", "food,portion,kcal\nLaksa,1 bowl,lots", "food,portion,kcal\n,1 bowl,600", "food,portion,kcal\nLaksa,1 bowl", "Laksa | 600 kcal", "food,portion,kcal\nLaksa,1 bowl,NaN"] {
            assert!(dish_lines(bad).is_err(), "{bad}");
        }
        assert!(dish_lines(&format!("food,portion,kcal\n{}", "Laksa,1 bowl,600\n".repeat(9000))).unwrap_err().contains("too long"));
    }

    #[test]
    fn csv_cells_are_quoted_and_never_formulas() {
        assert_eq!(csv_cell("Teh \"C\", iced"), "\"Teh \"\"C\"\", iced\"");
        assert_eq!(csv_cell("=1+1"), "\"'=1+1\"");
    }

    #[test]
    fn database_rejects_bad_meals() {
        let db = open_db(":memory:").unwrap();
        let add = |day: &str, category: &str, kcal: f64, photo: &str| {
            db.execute("INSERT INTO meals VALUES (NULL, ?, ?, 'Laksa', '', ?, 0, 0, 0, ?)", params![day, category, kcal, photo])
        };
        assert!(add("2026-12-22", "Lunch", 590.0, "").is_ok());
        assert!(add("2026-13-45", "Lunch", 590.0, "").is_err());
        assert!(add("2026-12-22", "Brunch", 590.0, "").is_err());
        assert!(add("2026-12-22", "Lunch", -1.0, "").is_err());
        assert!(add("2026-12-22", "Lunch", 590.0, "https://example.com/x.jpg").is_err());
    }
}
