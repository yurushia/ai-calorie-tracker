const $ = id => document.getElementById(id);
const form = $("meal"), field = form.elements;
const iso = d => d.toLocaleDateString("sv-SE"); // YYYY-MM-DD in local time
const shift = (day, n) => { const d = new Date(day + "T12:00"); d.setDate(d.getDate() + n); return iso(d); };
const show = n => Math.round(n).toLocaleString("en-SG");
let mealTimes = [];
// The server's `meal_at` follows the same rule for Telegram.
const mealAt = time => ["Breakfast", "Lunch", "Dinner"].find((_, i) => {
  const [from, to] = mealTimes.slice(i * 2);
  return from < to ? from <= time && time < to : from <= time || time < to;
}) ?? "Snack";
let today = iso(new Date()), day = today, shown = day, resume = null, editing = null, photo = "", large = "", opened = 0, scanned = null;

function el(tag, props = {}, ...children) {
  const node = Object.assign(document.createElement(tag), props);
  node.append(...children);
  return node;
}

async function api(path, method = "GET", body) {
  let res;
  try {
    res = await fetch(path, { method, headers: { "Content-Type": "application/json" }, body: body && JSON.stringify(body) });
  } catch {
    throw Error("Can't reach the server. Check your connection and try again.");
  }
  if (res.status === 401 && path !== "/api/login") {
    const dialogs = [...document.querySelectorAll("dialog")];
    resume ??= dialogs.find(d => d.open); // a half-filled form to finish after signing in
    dialogs.forEach(d => d.close());
    signIn();
  }
  const type = res.headers.get("Content-Type") ?? "";
  const data = type.includes("json") ? await res.json() : null;
  if (!res.ok) throw Error(data?.error ?? "That didn't work. Try again.");
  return data;
}

async function signIn() {
  $("app").hidden = true;
  $("login").hidden = false;
  const { first_time } = await api("/api/login").catch(() => ({}));
  $("login-title").textContent = first_time ? "Create a password" : "Sign in";
  $("login-button").textContent = first_time ? "Start" : "Sign in";
  $("login-help").hidden = !first_time;
  $("login").password.autocomplete = first_time ? "new-password" : "current-password";
}

$("login").onsubmit = async e => {
  e.preventDefault();
  const error = $("login").querySelector(".error"), button = $("login").querySelector("button");
  error.textContent = "";
  button.disabled = true;
  try {
    await api("/api/login", "POST", { password: $("login").password.value });
    $("login").reset();
    await load();
    if (resume && $("login").hidden) {
      resume.querySelector(".error").textContent = "";
      resume.showModal();
      resume = null;
    }
  } catch (err) {
    error.textContent = err.message;
  }
  button.disabled = false;
};

async function load() {
  const monday = shift(day, -((new Date(day + "T12:00").getDay() + 6) % 7));
  const wanted = day;
  try {
    const data = await api(`/api/meals?day=${day}&from=${monday}&to=${shift(monday, 6)}`);
    if (wanted !== day) return; // the user has already moved to another day
    $("login").hidden = true;
    $("app").hidden = false;
    $("problem").textContent = "";
    shown = day;
    mealTimes = data.meal_times;
    render(data, monday);
  } catch (err) {
    if (wanted === day) day = shown; // the page still shows the last day that loaded
    showDay();
    $("problem").textContent = err.message;
    if ($("login").hidden) $("app").hidden = false;
  }
}

function showDay() {
  $("title").textContent = day === today ? "Today" : day === shift(today, -1) ? "Yesterday"
    : new Date(day + "T12:00").toLocaleDateString("en-SG", { weekday: "short", day: "numeric", month: "short" });
  $("next").disabled = day >= today;
}

function render({ meals, days, goal }, monday) {
  const sum = key => meals.reduce((total, m) => total + m[key], 0);
  showDay();
  $("kcal").textContent = show(sum("kcal"));
  const left = Math.round(goal - sum("kcal"));
  $("goal").hidden = !goal;
  $("goal-bar").max = goal || 1;
  $("goal-bar").value = sum("kcal");
  $("goal-text").textContent = `${show(Math.abs(left))} kcal ${left < 0 ? "over" : day === today ? "left of" : "under"} your ${show(goal)} goal`;
  $("macros").replaceChildren(...["Protein", "Carbs", "Fat"].map(name =>
    el("div", {}, el("dt", { textContent: name }), el("dd", { textContent: show(sum(name.toLowerCase())) + " g" }))));

  const most = Math.max(...Object.values(days), 1);
  $("week").replaceChildren(...Array.from({ length: 7 }, (_, i) => {
    const date = shift(monday, i), kcal = days[date] ?? 0, height = kcal ? Math.max(kcal / most * 100, 6) : 3;
    const name = new Date(date + "T12:00").toLocaleDateString("en-SG", { weekday: "long" });
    const button = el("button", { disabled: date > today, title: `${show(kcal)} kcal`, onclick: () => go(date) });
    button.innerHTML = `<svg viewBox="0 0 40 100" preserveAspectRatio="none" aria-hidden="true"><rect y="${100 - height}" width="40" height="${height}" rx="6"/></svg>`;
    button.append(name.slice(0, 3), el("small", { textContent: kcal ? show(kcal) : "" }));
    button.setAttribute("aria-label", `${name}, ${show(kcal)} kcal`);
    if (date === day) button.setAttribute("aria-current", "date");
    return button;
  }));
  const logged = Object.values(days);
  $("average").textContent = logged.length
    ? `${show(logged.reduce((a, b) => a + b) / logged.length)} kcal a day on average, from ${logged.length} logged day${logged.length > 1 ? "s" : ""} this week`
    : "Nothing logged this week";

  $("meals").replaceChildren();
  for (const category of ["Breakfast", "Lunch", "Dinner", "Snack"]) {
    const group = meals.filter(m => m.category === category);
    if (!group.length) {
      $("meals").append(el("div", { className: "group none" }, el("h2", { textContent: category }),
        el("button", { className: "slot", textContent: `Add ${category.toLowerCase()}`, onclick: () => open(null, category) })));
      continue;
    }
    $("meals").append(el("div", { className: "group" },
      el("h2", { textContent: category }, el("span", { textContent: `${show(group.reduce((t, m) => t + m.kcal, 0))} kcal` })),
      ...group.map(m => el("button", { className: "row", onclick: () => open(m) },
        m.photo ? el("img", { src: m.photo, alt: "" }) : el("span", { className: "blank" }),
        el("span", {}, el("strong", { textContent: m.food }), el("small", { textContent: m.portion })),
        el("b", { textContent: show(m.kcal) })))));
  }
  if (!meals.length) $("meals").append(el("p", { className: "empty", textContent: "No meals on this day yet. Add one with a photo." }));
}

function go(date) {
  day = date;
  load();
}
// A page left open past midnight moves on to the new day, unless the user was looking at an older one.
function checkDate() {
  const now = iso(new Date());
  if (now === today) return false;
  const wasToday = day === today;
  today = now;
  go(wasToday ? now : day);
  return true;
}
document.onvisibilitychange = () => {
  if (document.hidden || checkDate() || !$("login").hidden || document.querySelector("dialog[open]")) return;
  load(); // the Telegram bot may have logged a meal meanwhile
};
$("prev").onclick = () => go(shift(day, -1));
$("next").onclick = () => go(shift(day, 1));

function setPhoto(small, full) {
  photo = small;
  large = full;
  $("preview").hidden = !small;
  $("preview").src = full || small || "data:,";
  $("photo-text").textContent = small ? "Change photo" : matchMedia("(hover: hover)").matches ? "Choose, drop or paste a photo" : "Take or choose a photo";
  $("scan").disabled = !full;
}

function setStatus(text, busy = false) {
  $("status").textContent = text;
  $("status").classList.toggle("busy", busy);
}

function setScanned(done) {
  if (!done) scanned = null;
  $("details").hidden = !done;
  $("manual").hidden = done;
  $("scan").textContent = done ? "Estimate again" : "Estimate calories";
  $("scan").className = done ? "plain" : "primary";
}

function open(meal, category) {
  opened++;
  $("file").disabled = false; // an abandoned scan may have left it off
  editing = meal ?? null;
  form.reset();
  field.day.max = iso(new Date());
  setStatus("");
  $("sheet-error").textContent = "";
  $("sheet-title").textContent = meal ? "Edit meal" : "Add a meal";
  $("scan-area").hidden = !!meal;
  setScanned(false);
  $("details").hidden = !meal;
  $("delete").hidden = !meal;
  setPhoto(meal?.photo ?? "", "");
  fill(meal ?? { day, category: category ?? mealAt(new Date().toTimeString().slice(0, 5)) });
  $("sheet").showModal();
}
$("add").onclick = () => { checkDate(); open(); };
$("close").onclick = () => $("sheet").close();

function fill(values) {
  for (const key of ["day", "category", "food", "portion", "kcal", "protein", "carbs", "fat"])
    if (key in values) field[key].value = typeof values[key] === "number" ? Math.round(values[key] * 10) / 10 : values[key];
}

// Redrawing shrinks the upload, turns HEIC into JPEG and drops the photo's location data.
function resize(image, size) {
  const scale = Math.min(1, size / Math.max(image.width, image.height));
  const canvas = el("canvas", { width: image.width * scale, height: image.height * scale });
  canvas.getContext("2d").drawImage(image, 0, 0, canvas.width, canvas.height);
  return canvas.toDataURL("image/jpeg", 0.8);
}

$("file").onchange = async () => {
  const file = $("file").files[0];
  if (!file) return;
  $("sheet-error").textContent = "";
  try {
    const image = await createImageBitmap(file);
    setPhoto(resize(image, 400), resize(image, 1024));
    if (!$("scan-area").hidden && !$("details").hidden) { // the numbers belong to the previous photo
      fill({ food: "", portion: "", kcal: "", protein: "", carbs: "", fat: "" });
      setScanned(false);
      setStatus("");
    }
  } catch {
    $("sheet-error").textContent = "This browser can't open that photo. Try a JPEG or PNG.";
  }
};

// A photo dropped beside the picker would otherwise replace the whole page.
document.ondragover = document.ondrop = e => { if (e.target !== $("file")) e.preventDefault(); };
document.onpaste = e => {
  if (!$("sheet").open || $("file").disabled || !e.clipboardData.files.length) return;
  e.preventDefault();
  $("file").files = e.clipboardData.files;
  $("file").onchange();
};

$("scan").onclick = async () => {
  const sheet = opened;
  $("sheet-error").textContent = "";
  setStatus("Looking at your meal. This can take up to a minute.", true);
  $("scan").disabled = $("file").disabled = true;
  try {
    const found = await api("/api/scan", "POST", { photo: large, note: $("note").value });
    if (sheet !== opened) return;
    fill(found);
    setScanned(true);
    scanned = { ...found, shown: field.kcal.value };
    setStatus([
      `Likely ${show(found.kcal_low)} to ${show(found.kcal_high)} kcal.`,
      found.matched && `Based on ${found.matched}.`,
      found.assumptions,
      ...found.items.map(i => `• ${i.name}, ${i.count === 1 ? "" : `${Math.round(i.count * 100) / 100} × `}${i.amount}: ${show(i.kcal * i.count)} kcal${{ user: " (your number)", label: " (from a label)" }[i.source] ?? ""}`),
    ].filter(Boolean).join("\n"));
    $("status").scrollIntoView({ block: "start" });
  } catch (err) {
    if (sheet !== opened) return;
    setStatus("");
    $("sheet-error").textContent = err.message;
  } finally {
    if (sheet === opened) {
      $("file").disabled = false;
      $("scan").disabled = !large;
    }
  }
};

$("note").onkeydown = e => {
  if (e.key !== "Enter" || e.isComposing) return;
  e.preventDefault(); // it would save the meal with the old numbers
  $("scan").click();
};

$("manual").onclick = () => {
  $("scan-area").hidden = true;
  $("details").hidden = false;
  field.food.focus();
};

form.onsubmit = async e => {
  e.preventDefault();
  if ($("details").hidden) return;
  const meal = { photo };
  for (const key of ["day", "category", "food", "portion"]) meal[key] = field[key].value.trim();
  for (const key of ["kcal", "protein", "carbs", "fat"]) meal[key] = Number(field[key].value);
  if (!editing) {
    // Remember the scan's foods. The user's own number for the meal only says something about a food if it is the only one.
    const mine = { name: meal.food, amount: meal.portion, kcal: meal.kcal, source: "user" };
    const [only, ...more] = scanned?.items ?? [];
    if (!scanned) meal.learn = [mine];
    else if (more.length || field.kcal.value === scanned.shown) meal.learn = scanned.learn;
    else if (meal.food !== scanned.food.trim() || meal.portion !== scanned.portion.trim()) meal.learn = [mine];
    else meal.learn = [{ ...scanned.learn[0], kcal: meal.kcal / only.count, source: "user" }];
  }
  await change(() => api(editing ? `/api/meals/${editing.id}` : "/api/meals", editing ? "PUT" : "POST", meal), meal.day);
};

$("delete").onclick = () => {
  if (confirm(`Delete ${editing.food}? This can't be undone.`)) change(() => api(`/api/meals/${editing.id}`, "DELETE"), day);
};

const me = $("me"), profile = $("profile");

async function openMe() {
  checkDate();
  $("me-error").textContent = "";
  $("weight").reset();
  $("weight").elements.day.value = $("weight").elements.day.max = today;
  if (await loadMe(true)) me.showModal();
}
$("me-open").onclick = openMe;
$("me-close").onclick = () => me.close();

async function loadMe(fillForm) {
  try {
    const data = await api("/api/me");
    if (fillForm) for (const [key, value] of Object.entries(data.profile)) profile.elements[key].value = value ?? "";
    renderMe(data);
    return true;
  } catch (err) {
    $(me.open ? "me-error" : "problem").textContent = err.message;
  }
}

function renderMe({ weights, goal, note }) {
  $("goal-now").textContent = goal
    ? `${show(goal)} kcal a day. ${note || "This is an estimate, not medical advice."}`
    : "Save your weight and every detail below to get a goal, or set your own. The calculation is for adults.";

  const date = day => new Date(day + "T12:00").toLocaleDateString("en-SG", { day: "numeric", month: "short" });
  const recent = weights.filter(w => w.day >= shift(today, -90)), first = recent[0], last = recent.at(-1);
  const change = last ? Math.round((last.kg - first.kg) * 10) / 10 : 0;
  $("trend").textContent = !last ? "Nothing logged in the last 90 days."
    : recent.length === 1 ? `${last.kg} kg on ${date(last.day)}`
    : `${last.kg} kg, ${change ? `${change < 0 ? "down" : "up"} ${Math.abs(change)} kg` : "no change"} since ${date(first.day)}`;

  $("chart").replaceChildren();
  if (recent.length > 1) {
    const start = Date.parse(first.day), span = Date.parse(last.day) - start;
    const low = Math.min(...recent.map(w => w.kg)), range = Math.max(...recent.map(w => w.kg)) - low || 1;
    const points = recent.map(w => [6 + (Date.parse(w.day) - start) / span * 388, 94 - (w.kg - low) / range * 88]);
    $("chart").innerHTML = `<svg viewBox="0 0 400 100" aria-hidden="true"><polyline points="${points.join(" ")}"/>${
      points.map(([x, y]) => `<circle cx="${x}" cy="${y}" r="3.5"/>`).join("")}</svg>`;
  }

  $("weights").replaceChildren(...weights.slice(-5).reverse().map(w => el("li", {},
    el("span", { textContent: date(w.day) }), el("b", { textContent: `${w.kg} kg` }),
    el("button", { className: "plain danger", textContent: "Remove", ariaLabel: `Remove ${w.kg} kg on ${date(w.day)}`,
      onclick: () => saveMe(() => api(`/api/weights/${w.day}`, "DELETE")) }))));
}

async function saveMe(request) {
  $("me-error").textContent = "";
  try {
    await request();
    await loadMe();
    load();
    return true;
  } catch (err) {
    $("me-error").textContent = err.message;
  }
}

$("weight").onsubmit = async e => {
  e.preventDefault();
  const { kg, day } = $("weight").elements;
  if (await saveMe(() => api("/api/weights", "PUT", { day: day.value, kg: Number(kg.value) }))) kg.value = "";
};

profile.onsubmit = e => {
  e.preventDefault();
  const values = Object.fromEntries(new FormData(profile));
  for (const key in values) values[key] ||= null;
  for (const key of ["birth_year", "height", "own_goal"]) values[key] &&= Number(values[key]);
  saveMe(() => api("/api/me", "PUT", values));
};

// Asks for a sign-in if one is needed; a plain download link would just fail.
for (const link of document.querySelectorAll("a")) link.onclick = async e => {
  const error = link.closest("dialog").querySelector(".error");
  e.preventDefault();
  error.textContent = "";
  try {
    await api("/api/me");
    location = link.href;
  } catch (err) {
    error.textContent = err.message;
  }
};

const dollars = n => "US$" + n.toFixed(n && n < 1 ? 4 : 2);

async function loadUsage() {
  const { today, month, all, models } = await api("/api/usage");
  $("usage-error").textContent = "";
  $("usage-cost").replaceChildren(el("b", { textContent: dollars(month.cost) }), " this month");
  $("usage-rows").replaceChildren(...[["Today", today], ["This month", month], ["All time", all]].map(([name, u]) => el("tr", {},
    el("th", { scope: "row", textContent: name }), ...[show(u.scans), show(u.input), show(u.output), dollars(u.cost)].map(textContent => el("td", { textContent })))));
  const priced = all.scans - all.unpriced;
  $("usage-note").textContent = (priced ? `About ${dollars(all.cost / priced)} a scan. ` : "")
    + (all.unpriced ? `The cost leaves out scans with no price (${show(all.unpriced)}). Add it below. ` : "")
    + "This is an estimate. Your AI provider's site shows the real bill.";
  $("prices").replaceChildren(...models.map(m => {
    const input = (label, value) => el("input", { type: "number", inputMode: "decimal", min: 0, max: 10000, step: "any", required: true, value: value ?? "", ariaLabel: `${label} price for ${m.model}` });
    const into = input("Tokens in", m.price?.[0]), out = input("Tokens out", m.price?.[1]);
    const row = el("form", {},
      el("p", {}, el("b", { textContent: m.model }), el("span", { className: "quiet", textContent: `${m.current ? "In use, " : ""}${show(m.scans)} scan${m.scans === 1 ? "" : "s"}, ${m.price ? dollars(m.cost) : "no price yet"}` })),
      el("label", {}, "Tokens in", into), el("label", {}, "Tokens out", out), el("button", { className: "plain", textContent: "Save", ariaLabel: `Save price for ${m.model}` }));
    row.onsubmit = async e => {
      e.preventDefault();
      try {
        await api("/api/usage", "PUT", { model: m.model, input: Number(into.value), output: Number(out.value) });
        await loadUsage();
      } catch (err) {
        $("usage-error").textContent = err.message;
      }
    };
    return row;
  }));
}

$("usage-open").onclick = async () => {
  try {
    await loadUsage();
    $("usage").showModal();
  } catch (err) {
    $("problem").textContent = err.message;
  }
};
$("usage-close").onclick = () => $("usage").close();

const settings = $("settings"), options = $("options");

function showLean() {
  const percent = Number(options.elements.lean.value);
  $("lean-example").textContent = `${percent}%: a meal of 750 to 1,200 kcal counts as ${show(750 + percent / 100 * 450)}.`;
}
options.elements.lean.oninput = showLean;

async function fillSettings() {
  const saved = await api("/api/settings");
  options.reset();
  for (const key of ["ai_model", "telegram_user", "backup_every", "lean"]) options.elements[key].value = saved[key];
  for (const key of ["ai_key", "telegram_token"]) options.elements[key].placeholder = saved[key] ? "Saved. Type to replace it" : "Not set";
  showLean();
  mealTimes = saved.meal_times;
  options.elements.meal_times.forEach((input, i) => input.value = mealTimes[i]);
  const last = saved.last_backup && new Date(saved.last_backup + "T12:00").toLocaleDateString("en-SG", { day: "numeric", month: "short", year: "numeric" });
  $("last-backup").textContent = last ? `Last automatic backup: ${last}. The latest two are kept.` : "No automatic backup yet. If this stays here for an hour, check the server log.";
  $("bot-off").hidden = !saved.telegram_token;
}

$("settings-open").onclick = async () => {
  $("settings-error").textContent = $("settings-status").textContent = "";
  try {
    await fillSettings();
    settings.showModal();
  } catch (err) {
    $("problem").textContent = err.message;
  }
};
$("settings-close").onclick = () => settings.close();

options.onsubmit = async e => {
  e.preventDefault();
  const button = options.querySelector(".primary");
  $("settings-error").textContent = $("settings-status").textContent = "";
  button.disabled = true;
  try {
    await api("/api/settings", "PUT", { ...Object.fromEntries(new FormData(options)), meal_times: new FormData(options).getAll("meal_times"), telegram_off: options.elements.telegram_off.checked });
    await fillSettings();
    $("settings-status").textContent = "Saved. Telegram changes can take up to a minute.";
  } catch (err) {
    $("settings-error").textContent = err.message;
  }
  button.disabled = false;
};

const foods = $("foods");

async function loadFoods() {
  const all = await api("/api/foods");
  $("food-list").replaceChildren(...all.map(f => {
    const amount = el("input", { value: f.amount, maxLength: 200, autocomplete: "off", ariaLabel: `Amount of ${f.name}` });
    const kcal = el("input", { type: "number", inputMode: "decimal", min: 0, max: 20000, step: "any", required: true, value: Math.round(f.kcal * 10) / 10, ariaLabel: `Calories in ${f.name}` });
    const remove = el("button", { type: "button", className: "danger", textContent: "Delete", ariaLabel: `Delete ${f.name}` });
    remove.onclick = () => changeFood(() => api(`/api/foods/${f.id}`, "DELETE"), `Deleted ${f.name}.`);
    const row = el("form", { className: "food" },
      el("p", {}, el("b", { textContent: f.name }), el("span", { className: "quiet", textContent: { user: "Your number", label: "From a label", guess: "AI's guess" }[f.source] })),
      remove, amount, kcal, el("button", { className: "soft", textContent: "Save", ariaLabel: `Save ${f.name}` }));
    row.dataset.name = f.name.toLowerCase();
    row.onsubmit = e => {
      e.preventDefault();
      changeFood(() => api("/api/foods", "PUT", { name: f.name, amount: amount.value.trim(), kcal: Number(kcal.value) }), `Saved ${f.name}.`);
    };
    return row;
  }));
  searchFoods();
}

function searchFoods() {
  const wanted = $("food-search").value.trim().toLowerCase(), rows = [...$("food-list").children];
  for (const row of rows) row.hidden = !row.dataset.name.includes(wanted);
  $("foods-empty").textContent = rows.some(r => !r.hidden) ? "" : rows.length ? "No food has that name." : "Nothing yet. Foods appear here after you log a meal.";
}
$("food-search").oninput = searchFoods;

async function changeFood(request, done) {
  $("foods-status").textContent = $("foods-error").textContent = "";
  try {
    await request();
    await loadFoods();
    $("foods-status").textContent = done;
    return true;
  } catch (err) {
    $("foods-error").textContent = err.message;
  }
}

$("foods-open").onclick = async () => {
  $("food-search").value = "";
  if (await changeFood(() => {}, "")) foods.showModal();
  else $("settings-error").textContent = $("foods-error").textContent;
};
$("foods-close").onclick = () => foods.close();

$("food-add").onsubmit = async e => {
  e.preventDefault();
  const { name, amount, kcal } = Object.fromEntries(new FormData($("food-add")));
  if (await changeFood(() => api("/api/foods", "PUT", { name: name.trim(), amount: amount.trim(), kcal: Number(kcal) }), `Saved ${name.trim()}.`)) $("food-add").reset();
};

async function change(request, date) {
  const buttons = $("details").querySelectorAll("button");
  buttons.forEach(b => b.disabled = true);
  try {
    await request();
    $("sheet").close();
    go(date);
  } catch (err) {
    $("sheet-error").textContent = err.message;
  }
  buttons.forEach(b => b.disabled = false);
}

// The menu closes after a choice, a click elsewhere, or Escape.
const menu = $("menu"), menuButton = menu.querySelector("summary");
document.addEventListener("click", e => { if (!menuButton.contains(e.target)) menu.open = false; });
menu.onkeydown = e => {
  if (e.key !== "Escape") return;
  menu.open = false;
  menuButton.focus();
};

for (const box of document.querySelectorAll(".show-password")) {
  const input = box.form.elements[box.dataset.input];
  box.onchange = () => input.type = box.checked ? "text" : "password";
  box.form.addEventListener("reset", () => input.type = "password");
}

load();
