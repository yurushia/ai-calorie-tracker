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

const DISHES: &str = include_str!("../dishes.txt");
const PROMPT: &str = "You estimate calories for meals eaten in Singapore, from one photo. \
Name the dish as a local would. Judge the portion from the plate, bowl and cutlery. Count everything visible, \
including drinks, sauces and sides, and allow for cooking oil and coconut milk you cannot see. \
If a dish in the reference list matches, use its calories for that item, and put its name in `matched`; otherwise leave `matched` empty. \
If the photo shows a nutrition label, copy its numbers instead of estimating: use the per-serving column, \
with `count` for the servings eaten if the note says so, otherwise one serving, and say which in `portion`. \
The user's note overrides what you see, for example `ate half`. State what you had to assume in `assumptions`, \
in under 20 words. \
kcal is your best estimate for the whole meal, the sum of its items, and kcal_low and kcal_high are a realistic range around it. \
If the meal's calories come from a label or the user's note, set all three to the same number. Macros are grams for the whole meal. \
The meal's `source` is `user` if the note states its total calories, `label` if they are all from a label, and otherwise `guess`. \
If there is no food in the photo, return an empty `food` and zeros.";

const EDIT_PROMPT: &str = "You correct one saved meal eaten in Singapore. You get the meal as it is saved now, and what the user says \
is wrong or missing. Return the whole meal after the correction. Change only what the user's words affect, and copy everything else exactly. \
If the amount eaten changes, change the `count` of the items it affects, scale kcal and every macro, and update `portion`. \
If something was added or left out, add or remove its item, change the calories and macros, and mention it in `portion`. \
If it was a different dish, rename it and estimate it again, using the reference list if it has that dish. \
Numbers the user gives are final. kcal must be the sum of the items. \
If `items` is empty, split the corrected meal into items. In `assumptions`, say what you changed, in under 20 words. \
The meal's `source` is `user` if the user states its new total calories, and otherwise `guess`. Copy the sources of items that don't change. \
If the user's words don't ask for a change to the food, amount or numbers, return an empty `food` and zeros.";

/// How both prompts split a meal, so that its items can be recognised the next time.
const ITEMS_PROMPT: &str = "`items` is the base dish and its extras, at most 20. \
Keep an ordinary dish whole and give it a typical value: lontong, laksa or chicken rice is one item, never its gravy, rice cake or oil. \
Anything added to the usual dish is its own item: tom yum noodles with fried egg and shrimp are `Tom yum noodles`, `Fried egg` and `Shrimp`, \
and the noodles then don't include the egg or shrimp. \
A box or plate of separate foods has no base dish: list the rice and each kind of stick, meat, side or drink. \
A packaged snack or drink is one item. List every food the note names. \
For each item, `name` is short and general, without amounts or extras, `amount` is one unit such as `1 egg`, `1 stick` or `1 bowl`, \
`kcal` is for that one unit, and `count` is how many units were eaten, such as 2 or 0.5. \
An item's `source` is `user` if the user states its calories, `label` if you read them on a label, and otherwise `guess`. \
Look for each item in the user's foods first. If one is the same food, even if it is worded differently, set `food` to its number, \
copy its name, amount and kcal, and set `count` in that amount. Otherwise set `food` to 0.";

const JPEG: &str = "data:image/jpeg;base64,";

struct App {
    db: Mutex<Connection>,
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
    #[serde(default)]
    items: Vec<Item>,
    #[serde(default = "guess")]
    source: String,
    /// What to remember once the meal is saved, before leaning. Otherwise the same food would drift.
    #[serde(default, skip_deserializing)]
    learn: Vec<Item>,
}

fn guess() -> String {
    "guess".into()
}

/// A base dish or an extra in a meal, or a food to remember.
#[derive(Clone, Serialize, Deserialize)]
struct Item {
    /// The AI's answer for which of the user's foods this is, or 0.
    #[serde(default, skip_serializing)]
    food: i64,
    name: String,
    /// One unit, such as `1 stick`.
    amount: String,
    /// For one unit.
    kcal: f64,
    #[serde(default = "one")]
    count: f64,
    /// `user`, `label` or `guess`. In a list to remember, `known` is one that is remembered already.
    #[serde(default = "guess")]
    source: String,
}

fn one() -> f64 {
    1.0
}

impl Item {
    fn is_valid(&self) -> bool {
        (1..=200).contains(&self.name.trim().chars().count()) && self.amount.chars().count() <= 200 && (0.0..=20000.0).contains(&self.kcal)
    }

    fn total(&self) -> f64 {
        self.kcal * self.count
    }
}

/// A meal from the web page, with what to remember from it.
#[derive(Deserialize)]
struct NewMeal {
    #[serde(flatten)]
    meal: Meal,
    #[serde(default)]
    learn: Vec<Item>,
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
        CREATE TABLE IF NOT EXISTS foods (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE COLLATE NOCASE CHECK (length(trim(name)) BETWEEN 1 AND 200),
            amount TEXT NOT NULL CHECK (length(amount) <= 200),
            kcal REAL NOT NULL CHECK (kcal BETWEEN 0 AND 20000),
            source TEXT NOT NULL CHECK (source IN ('user', 'label', 'guess')),
            used INTEGER NOT NULL DEFAULT (unixepoch())
        );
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
    // Until version 1, whole meals with all their extras were remembered as one food, which never matched again.
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? < 1 {
        db.execute_batch(
            "BEGIN;
            DELETE FROM foods WHERE source = 'guess' AND EXISTS (
                SELECT 1 FROM meals LEFT JOIN breakdowns ON meal = id
                WHERE trim(food) = foods.name COLLATE NOCASE AND (
                    json_array_length(items) > 1 OR food LIKE '% with %' OR food LIKE '% and %' OR food LIKE '%,%' OR portion LIKE '% plus %'
                )
            );
            PRAGMA user_version = 1;
            COMMIT;",
        )?;
    }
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
        .prepare("SELECT day, category, food, portion, kcal, protein, carbs, fat FROM meals ORDER BY day, id")?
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
    let (path, before) = (db.path().unwrap_or_default().to_owned(), backup_folder(&db).join("before-restore.db"));
    copy_db(&db, &before)?;
    drop(db);
    // Writing into the existing file keeps its owner, which matters in Docker.
    fs::write(path, fs::read(from)?)?;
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
    let meals = query
        .query_map([&range.day], read_meal)?
        .collect::<Result<Vec<_>, _>>()?;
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
    })
}

fn insert_meal(db: &Connection, m: &Meal) -> rusqlite::Result<i64> {
    db.execute(
        "INSERT INTO meals (day, category, food, portion, kcal, protein, carbs, fat, photo) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![m.day, m.category, m.food, m.portion, m.kcal, m.protein, m.carbs, m.fat, m.photo],
    )?;
    Ok(db.last_insert_rowid())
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
    Ok(items.and_then(|items| serde_json::from_str(&items).ok()).unwrap_or_default())
}

/// Makes the items add up to the meal's calories, by changing the guessed ones if there are any.
fn fit_items(items: &mut Vec<Item>, kcal: f64) {
    let sum: f64 = items.iter().map(Item::total).sum();
    let guessed: f64 = items.iter().filter(|i| i.source == "guess").map(Item::total).sum();
    if sum == 0.0 && kcal > 0.0 {
        items.clear();
    }
    let only_guesses = guessed > 0.0 && kcal > sum - guessed;
    let by = if only_guesses { (kcal - (sum - guessed)) / guessed } else if sum > 0.0 { kcal / sum } else { 1.0 };
    for item in items {
        if !only_guesses || item.source == "guess" {
            item.kcal *= by;
        }
    }
}

/// Replaces the AI's numbers for foods the app remembers, then adds the meal up from its items.
/// `before` is the saved meal's items when correcting one. Its guesses have leaned already, so they stay.
fn settle(found: &mut Estimate, foods: &[(i64, Item)], before: Option<&[Item]>) {
    let stated = found.source != "guess";
    found.items.retain(|i| !i.name.trim().is_empty() && i.kcal >= 0.0 && i.count > 0.0);
    found.items.truncate(25); // a Telegram message has a size limit
    // A correction to a meal without items has to start from the saved total.
    let keep_total = stated || found.items.is_empty() || before.is_some_and(<[Item]>::is_empty);
    if found.items.is_empty() {
        let (name, amount) = (found.food.clone(), found.portion.clone());
        found.items.push(Item { food: 0, name, amount, kcal: found.kcal, count: 1.0, source: found.source.clone() });
    }
    if let [only] = &mut found.items[..] && stated {
        (only.kcal, only.source) = (found.kcal / only.count, found.source.clone());
    }
    found.learn.clear();
    for item in &mut found.items {
        item.name = item.name.trim().chars().take(60).collect();
        item.amount = item.amount.trim().chars().take(40).collect();
        let mut learn = Item { count: 1.0, ..item.clone() };
        let same = |f: &Item| f.name.to_lowercase() == item.name.to_lowercase() && f.amount.to_lowercase() == item.amount.to_lowercase();
        if let Some((_, known)) = foods.iter().find(|(id, _)| *id == item.food).or_else(|| foods.iter().find(|(_, f)| same(f))) {
            item.name = known.name.clone();
            learn.name = known.name.clone();
            if item.source == "guess" {
                learn.source = "known".into();
                if before.is_none() || known.source != "guess" {
                    *item = Item { count: item.count, ..known.clone() };
                }
            }
        }
        found.learn.push(learn);
    }
    if keep_total {
        return fit_items(&mut found.items, found.kcal);
    }
    let sum: f64 = found.items.iter().map(Item::total).sum();
    let guessed: f64 = found.items.iter().filter(|i| i.source == "guess").map(Item::total).sum();
    if found.kcal > 0.0 {
        // Only the guessed part of the meal is uncertain.
        let range = (found.kcal_low..=found.kcal_high).contains(&found.kcal);
        let edge = |kcal: f64| sum - guessed + guessed * if range { kcal / found.kcal } else { 1.0 };
        (found.kcal_low, found.kcal_high) = (edge(found.kcal_low), edge(found.kcal_high));
        for n in [&mut found.protein, &mut found.carbs, &mut found.fat] {
            *n *= sum / found.kcal;
        }
    }
    found.kcal = sum;
}

/// Remembers the calories of foods. A guess never replaces what is already known.
fn learn(db: &Connection, foods: &[Item]) -> rusqlite::Result<()> {
    for f in foods.iter().filter(|f| f.is_valid()) {
        let known = db.execute("UPDATE foods SET used = unixepoch() WHERE name = ?", [f.name.trim()])? > 0;
        match f.source.as_str() {
            "user" | "label" => db.execute(
                "INSERT INTO foods (name, amount, kcal, source) VALUES (?, ?, ?, ?)
                ON CONFLICT (name) DO UPDATE SET amount = excluded.amount, kcal = excluded.kcal, source = excluded.source",
                params![f.name.trim(), f.amount, f.kcal, f.source],
            )?,
            "guess" if !known => db.execute(
                "INSERT INTO foods (name, amount, kcal, source) VALUES (?, ?, ?, 'guess')",
                params![f.name.trim(), f.amount, f.kcal],
            )?,
            _ => 0,
        };
    }
    Ok(())
}

/// The foods the user had most recently, with their numbers.
fn user_foods(db: &Connection) -> rusqlite::Result<Vec<(i64, Item)>> {
    db.prepare("SELECT id, name, amount, kcal, source FROM foods ORDER BY used DESC, id DESC LIMIT 200")?
        .query_map([], |r| Ok((r.get(0)?, Item { food: 0, name: r.get(1)?, amount: r.get(2)?, kcal: r.get(3)?, count: 1.0, source: r.get(4)? })))?
        .collect()
}

fn food_list(foods: &[(i64, Item)]) -> String {
    foods.iter().map(|(id, f)| format!("{id} | {} | {} | {:.0} kcal\n", f.name, f.amount, f.kcal)).collect()
}

async fn list_foods(State(app): Shared) -> Result<Json<Value>, Error> {
    let db = app.db.lock().await;
    let foods = db
        .prepare("SELECT id, name, amount, kcal, source FROM foods ORDER BY name")?
        .query_map([], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "name": r.get::<_, String>(1)?, "amount": r.get::<_, String>(2)?,
                "kcal": r.get::<_, f64>(3)?, "source": r.get::<_, String>(4)? }))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(json!(foods)))
}

/// Adds a food, or changes the one with that name.
async fn save_food(State(app): Shared, Json(mut food): Json<Item>) -> Result<StatusCode, Error> {
    if !food.is_valid() {
        return Err(Error(StatusCode::BAD_REQUEST, "Check the name and calories.".into()));
    }
    food.source = "user".into();
    learn(&*app.db.lock().await, &[food])?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_food(State(app): Shared, Path(id): Path<i64>) -> Result<StatusCode, Error> {
    app.db.lock().await.execute("DELETE FROM foods WHERE id = ?", [id])?;
    Ok(StatusCode::NO_CONTENT)
}

fn update_meal(db: &Connection, id: i64, m: &Meal) -> rusqlite::Result<usize> {
    db.execute(
        "UPDATE meals SET day = ?, category = ?, food = ?, portion = ?, kcal = ?, protein = ?, carbs = ?, fat = ?, photo = ? WHERE id = ?",
        params![m.day, m.category, m.food, m.portion, m.kcal, m.protein, m.carbs, m.fat, m.photo, id],
    )
}

async fn add(State(app): Shared, Json(new): Json<NewMeal>) -> Result<StatusCode, Error> {
    let mut db = app.db.lock().await;
    let both = db.transaction()?;
    insert_meal(&both, &new.meal)?;
    learn(&both, &new.learn)?;
    both.commit()?;
    Ok(StatusCode::CREATED)
}

async fn update(State(app): Shared, Path(id): Path<i64>, Json(m): Json<Meal>) -> Result<StatusCode, Error> {
    let mut db = app.db.lock().await;
    let both = db.transaction()?;
    let before = both.query_row("SELECT * FROM meals WHERE id = ?", [id], read_meal).optional()?;
    let Some(before) = before else { return Ok(StatusCode::NOT_FOUND) };
    let mut items = read_items(&both, id)?;
    update_meal(&both, id, &m)?;
    // A new number for a meal of one food is that food's number. The page rounds to one decimal.
    if let [only] = &mut items[..] && (before.kcal - m.kcal).abs() > 0.1 && (&before.food, &before.portion) == (&m.food, &m.portion) {
        (only.kcal, only.source) = (m.kcal / only.count, "user".into());
        learn(&both, &[Item { count: 1.0, ..only.clone() }])?;
        save_items(&both, id, &items)?;
    }
    both.commit()?;
    Ok(StatusCode::NO_CONTENT)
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

fn ask_ai(app: &App, scan: &Scan) -> Result<Estimate, String> {
    let content = json!([
        { "type": "image", "source": {
            "type": "base64", "media_type": "image/jpeg", "data": scan.photo.trim_start_matches(JPEG)
        }},
        { "type": "text", "text": format!("Note from the user: {}", if scan.note.is_empty() { "none" } else { &scan.note }) }
    ]);
    let mut found = estimate(app, PROMPT, content, None)?.ok_or("No food found in that photo. Try another, or enter the meal yourself.")?;
    let percent = setting_or(&app.db.blocking_lock(), "LEAN", "75").map_err(|e| Error::from(e).1)?;
    lean(&mut found, percent.parse().unwrap_or(75.0));
    Ok(found)
}

/// Moves an estimate to where the user wants it in its likely range: 0 is the lowest, 100 the highest.
/// Numbers the user or a label gave stay as they are.
fn lean(found: &mut Estimate, percent: f64) {
    let (low, high) = (found.kcal_low, found.kcal_high);
    if found.source != "guess" || found.kcal <= 0.0 || low >= high || !(low..=high).contains(&found.kcal) {
        return;
    }
    let target = (low + percent / 100.0 * (high - low)).round();
    for n in [&mut found.protein, &mut found.carbs, &mut found.fat] {
        *n *= target / found.kcal;
    }
    found.kcal = target;
    fit_items(&mut found.items, target);
}

/// Corrects a saved meal from what the user typed. Nothing if they didn't ask for a change.
fn ask_ai_to_edit(app: &App, meal: &Meal, items: &[Item], words: &str) -> Result<Option<Estimate>, String> {
    let percent = setting_or(&app.db.blocking_lock(), "LEAN", "75").map_err(|e| Error::from(e).1)?;
    let prompt = format!("{EDIT_PROMPT} If you have to estimate something, choose the number {percent}% of the way up its realistic range.");
    let now = json!({ "food": meal.food, "portion": meal.portion, "kcal": meal.kcal, "protein": meal.protein, "carbs": meal.carbs, "fat": meal.fat, "items": items });
    estimate(app, &prompt, json!(format!("Saved meal: {now}\nThe user says: {words}")), Some(items))
}

/// One paid request. Nothing if the AI answered that there is no food.
fn estimate(app: &App, prompt: &str, content: Value, before: Option<&[Item]>) -> Result<Option<Estimate>, String> {
    let settings = app.settings();
    if settings.ai_key.is_empty() {
        return Err("Photo scanning needs an Anthropic API key. Add it in Settings.".into());
    }
    let foods = user_foods(&app.db.blocking_lock()).map_err(|e| Error::from(e).1)?;
    let system = format!("{prompt}\n\n{ITEMS_PROMPT}\n\nReference dishes:\n{}\nThe user's foods, by number:\n{}", app.dishes, food_list(&foods));
    let text = json!({ "type": "string" });
    let number = json!({ "type": "number" });
    let source = json!({ "type": "string", "enum": ["user", "label", "guess"] });
    let fields = json!({
        "food": text, "portion": text, "kcal": number, "kcal_low": number, "kcal_high": number,
        "protein": number, "carbs": number, "fat": number, "matched": text, "assumptions": text, "source": source,
        "items": { "type": "array", "items": {
            "type": "object", "properties": { "food": { "type": "integer" }, "name": text, "amount": text, "kcal": number, "count": number, "source": source },
            "required": ["food", "name", "amount", "kcal", "count", "source"], "additionalProperties": false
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
    settle(&mut found, &foods, before);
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
        .route("/api/foods", get(list_foods).put(save_food))
        .route("/api/foods/{id}", delete(remove_food))
        .route("/api/me", get(me).put(save_me))
        .route("/api/weights", put(save_weight))
        .route("/api/weights/{day}", delete(remove_weight))
        .route("/api/export/meals.csv", get(export_meals))
        .route("/api/export/weight.csv", get(export_weights))
        .route("/api/export/backup", get(export_backup))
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
            assert!(system.contains("Kaya toast") && system.contains("My usual laksa"));
            let content = &body["messages"][0]["content"];
            assert_eq!(content[0]["source"], json!({ "type": "base64", "media_type": "image/jpeg", "data": "abcd" }));
            assert_eq!(content[1]["text"], "Note from the user: ate half");
            let estimate = json!({
                "food": "Laksa", "portion": "Half a bowl", "kcal": 300, "kcal_low": 200, "kcal_high": 400,
                "protein": 9, "carbs": 30, "fat": 16, "matched": "", "assumptions": "",
                "items": [{ "food": 1, "name": "Laksa", "amount": "1 bowl", "kcal": 1, "count": 0.5, "source": "guess" }, { "food": 0, "name": "Prawns", "amount": "1 prawn", "kcal": 25, "count": 4, "source": "user" }]
            });
            let blocks = json!([{ "type": "thinking", "thinking": "" }, { "type": "text", "text": estimate.to_string() }]);
            (StatusCode::OK, Json(json!({ "content": blocks, "usage": { "input_tokens": 21_000, "output_tokens": 500 } })))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = test_app(format!("http://{}", listener.local_addr().unwrap()));
        tokio::spawn(async { axum::serve(listener, Router::new().route("/", post(ai))).await });
        tokio::task::spawn_blocking(move || {
            let scan = Scan { photo: format!("{JPEG}abcd"), note: "ate half".into() };
            learn(&app.db.blocking_lock(), &[Item { food: 0, name: "My usual laksa".into(), amount: "1 bowl".into(), kcal: 400.0, count: 1.0, source: guess() }]).unwrap();
            let found = ask_ai(&app, &scan).unwrap();
            assert_eq!((found.food.as_str(), found.kcal, found.protein), ("Laksa", 333.0, 9.99), "three quarters of the way up the range of the guessed part");
            assert_eq!(found.items.iter().map(|i| i.total().round()).collect::<Vec<_>>(), [233.0, 100.0], "the user's number stays");
            assert_eq!(found.items[0].name, "My usual laksa", "matched by number, whatever the AI calls it");
            assert_eq!(found.learn.iter().map(|f| (f.kcal, f.source.as_str())).collect::<Vec<_>>(), [(1.0, "known"), (25.0, "user")]);
            save_setting(&app.db.blocking_lock(), "LEAN", "0").unwrap();
            let again = ask_ai(&app, &scan).unwrap();
            assert_eq!(again.kcal, 233.0, "0% is the lowest, and the user's prawns stay 100");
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
            for path in [meals, "/api/meals/1", "/api/scan", "/api/me", "/api/usage", "/api/settings", "/api/foods", "/api/foods/1", "/api/export/meals.csv", "/api/export/backup", "/api/not-written-yet"] {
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
        let item = |name: &str, kcal| Item { food: 0, name: name.into(), amount: "1".into(), kcal, count: 1.0, source: guess() };
        let mut items = vec![item("Rice", 200.0), Item { count: 2.0, ..item("Sausage", 100.0) }];
        fit_items(&mut items, 500.0);
        assert_eq!(items.iter().map(|i| (i.name.as_str(), i.total())).collect::<Vec<_>>(), [("Rice", 250.0), ("Sausage", 250.0)]);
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
        db.execute("DELETE FROM meals", []).unwrap();
        assert_eq!(left(), 0);
    }

    #[test]
    fn estimates_lean_unless_the_number_is_known() {
        let at = |percent, source: &str, low, kcal, high| {
            let mut found = Estimate { food: "Rice".into(), portion: String::new(), kcal, kcal_low: low, kcal_high: high, protein: 0.0, carbs: 0.0, fat: 0.0, matched: String::new(), assumptions: String::new(), items: vec![], source: source.into(), learn: vec![] };
            lean(&mut found, percent);
            found.kcal
        };
        assert_eq!([0.0, 50.0, 75.0, 100.0].map(|p| at(p, "guess", 750.0, 900.0, 1200.0)), [750.0, 975.0, 1088.0, 1200.0]);
        assert_eq!(at(100.0, "user", 750.0, 900.0, 1200.0), 900.0);
        assert_eq!(at(0.0, "guess", 47.5, 47.5, 47.5), 47.5, "a label is exact");
        assert_eq!((at(75.0, "guess", 0.0, 0.0, 0.0), at(75.0, "guess", 900.0, 500.0, 600.0)), (0.0, 500.0), "odd ranges change nothing");
    }

    #[test]
    fn foods_are_learned_and_guesses_never_replace_real_numbers() {
        let db = open_db(":memory:").unwrap();
        let food = |name: &str, kcal, source: &str| Item { food: 0, name: name.into(), amount: "1 stick".into(), kcal, count: 1.0, source: source.into() };
        let now = || user_foods(&db).unwrap().into_iter().map(|(_, f)| (f.name, f.kcal, f.source)).collect::<Vec<_>>();
        let sausage = |kcal, source: &str| vec![("Chicken sausage".to_owned(), kcal, source.to_owned())];
        learn(&db, &[food("Chicken sausage", 180.0, "guess")]).unwrap();
        learn(&db, &[food("chicken sausage ", 250.0, "guess")]).unwrap();
        assert_eq!(now(), sausage(180.0, "guess"), "the first guess stays, so a dish is always the same");
        learn(&db, &[food("Chicken Sausage", 100.0, "user")]).unwrap();
        learn(&db, &[food("Chicken sausage", 180.0, "guess"), food("Chicken sausage", 90.0, "known"), food("Unknown", 5.0, "known")]).unwrap();
        assert_eq!(now(), sausage(100.0, "user"));
        learn(&db, &[food("Chicken sausage", 110.0, "label"), food(" ", 1.0, "user"), food("Bad", f64::NAN, "user"), food("Bad", -1.0, "guess")]).unwrap();
        assert_eq!(now(), sausage(110.0, "label"));
    }

    #[test]
    fn meals_add_up_from_known_foods() {
        let item = |food, name: &str, kcal, count, source: &str| Item { food, name: name.into(), amount: "1 stick".into(), kcal, count, source: source.into() };
        let meal = |kcal, source: &str, items| Estimate {
            food: "Bento".into(), portion: "1 box".into(), kcal, kcal_low: kcal * 0.8, kcal_high: kcal * 1.2, protein: 10.0, carbs: 0.0, fat: 0.0,
            matched: String::new(), assumptions: String::new(), items, source: source.into(), learn: vec![],
        };
        let foods = [(5, item(0, "Jumbo sausage", 100.0, 1.0, "user")), (6, item(0, "Rice", 200.0, 1.0, "guess"))];
        let totals = |m: &Estimate| m.items.iter().map(|i| i.total().round()).collect::<Vec<_>>();

        let mut m = meal(500.0, "guess", vec![item(5, "Sausage", 150.0, 2.0, "guess"), item(0, "rice", 100.0, 1.0, "guess"), item(0, "Egg", 100.0, 1.0, "guess")]);
        settle(&mut m, &foods, None);
        assert_eq!((m.kcal, m.kcal_low, m.kcal_high, m.protein), (500.0, 440.0, 560.0, 10.0), "two sausages are always 200, and not uncertain");
        assert_eq!(totals(&m), [200.0, 200.0, 100.0]);
        assert_eq!(m.learn.iter().map(|f| f.source.as_str()).collect::<Vec<_>>(), ["known", "known", "guess"]);

        let mut m = meal(300.0, "guess", vec![item(5, "Sausage", 100.0, 1.0, "guess"), item(6, "Rice", 230.0, 1.0, "guess")]);
        settle(&mut m, &foods, Some(&foods.each_ref().map(|(_, f)| f.clone())));
        assert_eq!(totals(&m), [100.0, 230.0], "a correction keeps the meal's own guesses");

        let mut m = meal(570.0, "guess", vec![item(0, "Noodles", 400.0, 1.0, "guess"), item(5, "Sausage", 90.0, 1.0, "guess")]);
        settle(&mut m, &foods, Some(&[]));
        assert_eq!((m.kcal, totals(&m)), (570.0, vec![470.0, 100.0]), "a meal saved without items keeps its total");

        let mut m = meal(190.0, "label", vec![item(0, "Iced tea", 1.0, 2.0, "guess")]);
        settle(&mut m, &foods, None);
        assert_eq!((m.kcal, m.learn[0].kcal, m.learn[0].source.as_str()), (190.0, 95.0, "label"), "one serving is remembered, not both");

        let mut m = meal(900.0, "user", vec![item(5, "Sausage", 100.0, 1.0, "guess"), item(6, "Rice", 200.0, 1.0, "guess")]);
        settle(&mut m, &foods, None);
        assert_eq!((m.kcal, totals(&m)), (900.0, vec![100.0, 800.0]), "the user's total is final");
        assert!(m.learn.iter().all(|f| f.source == "known"), "a total says nothing about one food");

        let mut m = meal(590.0, "guess", vec![]);
        settle(&mut m, &foods, None);
        assert_eq!((m.kcal, m.items[0].name.as_str(), m.learn.len()), (590.0, "Bento", 1));
    }

    #[test]
    fn old_whole_meal_guesses_are_forgotten_once() {
        let path = env::temp_dir().join(format!("calorie-foods-test-{}.db", std::process::id()));
        let _ = fs::remove_file(&path);
        let open = || open_db(path.to_str().unwrap()).unwrap();
        let fill = "INSERT INTO foods (name, amount, kcal, source) VALUES
            ('Noodles with egg', '', 1, 'guess'), ('Bento', '', 1, 'guess'), ('Cookies', '', 1, 'guess'), ('Rice and egg', '', 1, 'user'), ('Bread with jam', '', 1, 'guess');";
        let db = open();
        db.execute_batch(&format!("PRAGMA user_version = 0; {fill}
            INSERT INTO meals (day, category, food, portion, kcal, protein, carbs, fat, photo) SELECT '2026-12-23', 'Lunch', name, '', 1, 0, 0, 0, '' FROM foods WHERE name <> 'Bread with jam';
            INSERT INTO breakdowns SELECT id, '[{{}},{{}}]' FROM meals WHERE food = 'Bento';")).unwrap();
        drop(db);
        let names = |db: &Connection| { let mut n: Vec<_> = user_foods(db).unwrap().into_iter().map(|(_, f)| f.name).collect(); n.sort(); n };
        let db = open();
        assert_eq!(names(&db), ["Bread with jam", "Cookies", "Rice and egg"], "the user's numbers, single foods and foods that aren't meals stay");
        assert_eq!(db.query_row("SELECT count(*) FROM meals", [], |r| r.get::<_, i64>(0)).unwrap(), 4);
        db.execute_batch(&format!("DELETE FROM foods; {fill}")).unwrap();
        drop(db);
        assert_eq!(names(&open()).len(), 5, "only once");
        fs::remove_file(&path).unwrap();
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
