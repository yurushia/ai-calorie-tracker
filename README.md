# Calorie tracker

Photograph a meal, pick breakfast, lunch, dinner or snack, and an AI model estimates the calories. A slider in **Settings** sets whether estimates count low or high in their likely range. You can correct the numbers before saving. To eat something again, open it on an earlier day and choose **Log again today**. It keeps its meal, so a breakfast is logged as breakfast at any time of day. It's one small Rust program with a SQLite file, in one container.

**Goal and weight** works out a daily calorie goal from your details and latest weight (Mifflin-St Jeor formula), shows your weight trend, and downloads your meals and weight as spreadsheets. The scanner also reads photos of nutrition labels.

## Install on Unraid

You need the **Docker Compose Manager** plugin, from the Apps tab. Then paste this into the Unraid terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/yurushia/ai-calorie-tracker/main/install.sh | sh
```

The first build takes a few minutes. Then:

1. Open `http://<your server>:28417` straight away and create a password. Until you do, anyone who can reach the page could.
2. Under **Settings**, add your [Anthropic API key](https://platform.claude.com/settings/keys).

Run the same line again to update. Your meals, settings and backups are in the `data` folder, which updates don't touch. On another Linux server, name a folder by ending the line with `| sudo sh -s -- /your/folder` instead of `| sh`.

To bring meals from another copy of the app, stop both, put its `meals.db` in `data`, then run the line again.

Everything is set in the app and takes effect without a restart. **Meal times** decide whether a new meal counts as breakfast, lunch, dinner or a snack. The password and keys are stored in the database, so keep backups private. A restart signs everyone out.

Forgot the password? This prints a new one and keeps your meals and settings:

```sh
docker compose run --rm meals /app reset-password
docker compose restart
```

Photos are read by Claude Haiku 5.5 through the Anthropic API.

## Telegram bot (optional)

Send meal photos, or type what you ate, to a Telegram bot instead of opening the app. The app connects out to Telegram, so no port needs opening.

1. In Telegram, send `/newbot` to @BotFather and enter the token in the app under **Settings**.
2. Message your bot. The app's log (`docker compose logs`) shows your ID. Enter it in **Settings** too.

No photo? Type what you had, such as "2 slices of toast for breakfast", and the AI estimates and logs it. If you don't say which meal it was, the time you sent it decides. To log another day, name it, such as "1 Yakult for yesterday's snack" or "laksa for lunch on 27 December". Photo captions work the same way. **AI usage** counts it like a scan.

Tap **Breakdown** under a meal to see the calories of each part. To correct a meal, tap **Edit** under it and type what to change, such as "I only ate half" or "I also had a fried egg". The AI adjusts the meal, and **AI usage** counts it like a scan.

The bot answers only that account. Only one running copy of the app can use a bot, so make a second bot for testing. Photos sent this way pass through Telegram, and bot chats aren't end-to-end encrypted.

## AI usage

**AI usage** in the menu shows scans, tokens and cost. It works for any model you enter in **Settings**. The app knows the prices of current Claude models. For any other model, or when a price changes, enter the price on the same page.

## Keep it private

The app itself uses plain HTTP. Use it on your home network, through Tailscale, or behind an HTTPS reverse proxy. Don't forward port 28417 to the internet.

Photos are shrunk in the browser, which also removes their location data. A 1024-pixel copy goes to the AI provider, and a 400-pixel copy is kept with the meal.

## Dish list

The AI gets a list of dishes with known calories with every photo. To use your own, open Settings > Dish list and drop in a CSV file with the columns `food`, `portion` and `kcal`. Download the current list there to start from it. A longer list makes each scan cost a little more.

The built-in list uses Taiwan FDA food composition data ([data.gov.tw 8543](https://data.gov.tw/dataset/8543), Open Government Data License, version 1.0) and estimates made from USDA FoodData Central ingredients (public domain). Portions are approximate.

## Back up

The app copies its database every week, or every 2 weeks if you choose that under **Settings**, into a `backups` folder beside it (`/data/backups` in Docker) and keeps the last 2. They hold your password and keys, so keep them private. They're on the same disk, so also use **Download backup** under **Settings** now and then and keep that file somewhere else. A download leaves out your password and keys.

To restore a backup:

```sh
docker compose stop
docker compose run --rm -v ./meals-backup.db:/restore.db:ro meals /app restore /restore.db
docker compose start
```

For an automatic backup, use `/app restore /data/backups/meals-2026-12-22.db` without the `-v` part. What was there before is kept as `backups/before-restore.db`. After restoring a download, open the app straight away to create a password, then add your keys in **Settings**.

Without Docker, stop the app and run `cargo run --release restore <file>`.

Without Docker, `cargo run --release` starts the app on the same port.
