// Movies to and from Letterboxd, by file: one for its own import page, and the
// export it gives its users. 2LogIt never signs in to Letterboxd.
import { api, describeError } from "../api.js";
import { el, emptyState, labeled, select } from "../dom.js";
import { dateInput, plainDateText, todayInput } from "../format.js";
import { icon } from "../icons.js";
import { smallStars } from "../marks.js";
import { markNav, navigate } from "../navigate.js";
import { mountView } from "../view.js";

const PAGE = 200; // the engine's largest page, and the most it imports at once
const count = (n) => `${n.toLocaleString()} ${n === 1 ? "movie" : "movies"}`;
const nameOf = (movie) => (movie.year ? `${movie.title} (${movie.year})` : movie.title);

async function all(sent) {
  const movies = new Map(); // by id: while a movie plays, a row can move to the next page
  for (let offset = 0; ; offset += PAGE) {
    const page = await api.letterboxdMovies({ sent, limit: PAGE, offset });
    for (const movie of page.items) movies.set(movie.subject_id, movie);
    if (offset + PAGE >= page.total) return [...movies.values()];
  }
}

const PERIODS = [["all", "All time"], ["7", "Last 7 days"], ["30", "Last 30 days"], ["month", "This month"], ["last_month", "Last month"],
  ["year", "This year"], ["last_year", "Last year"], ["custom", "Choose dates"]];

/** The first and last day ("YYYY-MM-DD") of a period; null: all time. */
function periodDays(id, now = new Date()) {
  const day = (y, m, d) => dateInput(new Date(y, m, d).getTime());
  const [y, m, d] = [now.getFullYear(), now.getMonth(), now.getDate()];
  if (id === "month") return [day(y, m, 1), day(y, m + 1, 0)];
  if (id === "last_month") return [day(y, m - 1, 1), day(y, m, 0)];
  if (id === "year") return [day(y, 0, 1), day(y, 11, 31)];
  if (id === "last_year") return [day(y - 1, 0, 1), day(y - 1, 11, 31)];
  return id === "all" ? null : [day(y, m, d - Number(id) + 1), day(y, m, d)];
}

/** Fields to choose a time. onChange(inside): inside(day) says whether a day is in it; null: all time. */
function periodField(onChange, label = "Watched") {
  const pick = select(PERIODS, "all");
  const from = el("input", { type: "date", max: todayInput() });
  const to = el("input", { type: "date", max: todayInput() });
  const custom = el("div", { class: "toolbar", hidden: true }, labeled("From", from), labeled("To", to));
  function change() {
    custom.hidden = pick.value !== "custom";
    const range = pick.value === "custom" ? (from.value || to.value ? [from.value, to.value || "9999"] : null) : periodDays(pick.value);
    onChange(range && ((day) => day >= range[0] && day <= range[1]));
  }
  for (const input of [pick, from, to]) input.addEventListener("change", change);
  return el("div", { class: "toolbar letterboxd-period" }, labeled(label, pick), custom);
}

/**
 * Movies (`noun`) with a checkbox each. rows: [{movie, fits(inside), cell, checked}].
 * buttons(say) makes the buttons: [{node, text(n)?, work(picked)}].
 * With `period`, only movies watched in the chosen time are shown and picked:
 * those for which fits(inside) is true (see periodField); `when` is its label.
 * `kinds` ([[kind, words]]) adds a choice of movie.kind.
 */
export function chooser(rows, { period = false, when = "Watched", noun = ["movie", "movies"], kinds = null, busyText = "", buttons }) {
  for (const row of rows) {
    row.box = el("input", { type: "checkbox", checked: row.checked, "aria-label": nameOf(row.movie) });
    row.node = el("li", {}, el("label", {}, row.box, el("strong", { dir: "auto" }, nameOf(row.movie)),
      row.movie.author ? el("span", { class: "muted", dir: "auto" }, row.movie.author) : null,
      row.movie.duplicate_ids?.length ? el("span", { class: "muted", title: "The same movie is in your library more than once. You can merge the entries on its page." }, `${row.movie.duplicate_ids.length + 1} entries`) : null), smallStars(row.movie.rating) || el("span", { class: "muted" }, "Not rated"), row.cell);
  }
  const list = el("ul", { class: "letterboxd-list" }, rows.map((row) => row.node));
  const none = el("p", { class: "muted", hidden: true }, kinds ? "Nothing matches this choice." : period && when !== "Watched" ? `No ${noun[1]} in this time.` : `No ${noun[1]} watched in this time.`);
  const every = el("input", { type: "checkbox" });
  const everyText = el("span", {});
  const note = el("p", { class: "notice", role: "status", hidden: true });
  const say = (text, kind) => {
    note.className = `notice ${kind}`;
    note.textContent = text;
    note.hidden = false;
  };
  let shown = rows;
  let busy = false;
  const chosen = () => shown.filter((row) => row.box.checked);
  const made = buttons(say);
  let inside = null;
  const kindPick = kinds ? select([["", "All"], ...kinds], "") : null;
  // Another time picks the movies in it. Another kind only changes what is shown.
  function refilter(pickAgain) {
    if (pickAgain) {
      for (const row of rows) {
        if (!inside) row.allTime?.();
        row.box.checked = !inside || row.fits(inside);
      }
    }
    shown = rows.filter((row) => (!kindPick?.value || row.movie.kind === kindPick.value) && (!inside || row.fits(inside)));
    const visible = new Set(shown);
    for (const row of rows) row.node.hidden = !visible.has(row);
    note.hidden = true; // it was about the movies picked before
    paint();
  }
  const field = period ? periodField((chosenTime) => {
    inside = chosenTime;
    refilter(true);
  }, when) : null;
  if (kindPick) {
    field.prepend(labeled("Show", kindPick));
    kindPick.addEventListener("change", () => refilter(false));
  }

  function paint() {
    const n = chosen().length;
    every.checked = n > 0 && n === shown.length;
    every.indeterminate = n > 0 && n < shown.length;
    everyText.textContent = `${n.toLocaleString()} of ${shown.length.toLocaleString()} ${noun[shown.length === 1 ? 0 : 1]} selected`;
    list.hidden = !shown.length;
    none.hidden = Boolean(shown.length);
    for (const { node, text } of made) {
      if (text) node.textContent = text(n);
      node.disabled = busy || !n;
    }
    for (const input of [every, ...rows.map((row) => row.box), ...(field ? field.querySelectorAll("input, select") : [])]) input.disabled = busy;
  }
  for (const { node, work } of made) {
    node.addEventListener("click", async () => {
      busy = true;
      paint();
      if (busyText) say(busyText, "");
      try {
        await work(chosen());
      } catch (err) {
        const d = describeError(err);
        say(`${d.title}: ${d.text}`, "err");
      } finally {
        busy = false;
        paint();
      }
    });
  }
  every.addEventListener("change", () => {
    for (const row of shown) row.box.checked = every.checked;
    paint();
  });
  list.addEventListener("change", paint);
  // A date changed to another time leaves the list once the field is left.
  for (const row of rows) {
    row.date?.addEventListener("focusout", () => {
      if (!inside || row.node.hidden || row.fits(inside)) return;
      row.node.hidden = true;
      row.box.checked = false;
      shown = shown.filter((other) => other !== row);
      paint();
    });
  }
  paint();
  return [field, el("div", { class: "letterboxd-tools" }, el("label", {}, every, everyText), el("div", { class: "toolbar" }, made.map(({ node }) => node))), note, none, list];
}

function markButton(sent, view) {
  return { node: el("button", { type: "button" }, sent ? "Put back in Export" : "Mark as on Letterboxd"), async work(picked) {
    const ids = picked.flatMap((row) => [row.movie.subject_id, ...row.movie.duplicate_ids]);
    for (let i = 0; i < ids.length; i += PAGE) await api.setLetterboxdSent(ids.slice(i, i + PAGE), !sent);
    view().reload();
  } };
}

function exportTab(movies, view) {
  if (!movies.length) return [emptyState("Nothing to export", "Movies you finish or rate show up here until you mark them as being on Letterboxd.")];
  const rows = movies.map((movie) => {
    const days = movie.watched_utc_ms.map(dateInput);
    const last = days[days.length - 1] || "";
    const date = el("input", { type: "date", "aria-label": `Date watched, ${nameOf(movie)}`, max: todayInput(), value: last });
    let edited = false;
    date.addEventListener("change", () => { edited = true; });
    return { movie, date, cell: date, checked: true, fits(inside) {
      if (edited) return date.value ? inside(date.value) : days.some(inside);
      // Watched more than once: the last time in the chosen period.
      const day = days.filter(inside).pop();
      date.value = day || last;
      return Boolean(day);
    }, allTime() {
      if (!edited) date.value = last;
    } };
  });
  const save = (say) => ({ node: el("button", { type: "button", class: "primary" }, "Save file and open Letterboxd"), async work(picked) {
    const wrong = picked.find((row) => !row.date.checkValidity());
    if (wrong) {
      wrong.date.reportValidity();
      return;
    }
    const saved = await api.saveLetterboxdFile(`letterboxd-${todayInput()}.csv`, picked.map(({ movie, date }) => (
      { title: movie.title, year: movie.year, imdb_id: movie.imdb_id, rating: movie.rating, watched_date: date.value || null })));
    if (saved) say(`Saved ${count(picked.length)}. Choose the file on the Letterboxd page that opened. Once they are imported, press “Mark as on Letterboxd” here.`, "ok");
  } });
  return [el("p", { class: "muted" }, "The file has each movie's title, rating and the day you watched it. Clear a date to leave that movie out of your Letterboxd diary."),
    ...chooser(rows, { period: true, buttons: (say) => [markButton(false, view), save(say)] })];
}

function sentTab(movies, view) {
  if (!movies.length) return [emptyState("Nothing here yet", "Movies you import from Letterboxd, or mark as being there, are listed here.")];
  return chooser(movies.map((movie) => ({ movie, cell: el("span", {}), checked: false })), { buttons: () => [markButton(true, view)] });
}

/** "March 1, 2024, and 2 more days", "Watchlist", or nothing. */
function daysText(movie) {
  if (!movie.watched) return "Watchlist";
  const { dates } = movie;
  const more = dates.length - 1;
  return dates.length ? `${plainDateText(dates[more])}${more ? `, and ${more} more ${more === 1 ? "day" : "days"}` : ""}` : "No date";
}

function importTab(onImported) {
  const found = el("div", {});
  const note = el("p", { class: "notice", role: "status", hidden: true });
  const say = (text, kind) => {
    note.className = `notice ${kind}`;
    note.textContent = text;
    note.hidden = false;
  };
  const choose = el("button", { type: "button", class: "primary" }, "Choose file…");
  choose.addEventListener("click", async () => {
    choose.disabled = true;
    try {
      const movies = await api.readLetterboxdFile();
      if (!movies) return; // the dialog was closed
      note.hidden = true;
      const rows = movies.map((movie) => ({ movie, checked: true, fits: (inside) => movie.dates.some(inside), cell: el("span", { class: "muted" }, daysText(movie)) }));
      found.replaceChildren(...chooser(rows, { period: true, busyText: "Importing…", buttons: () => [{
        node: el("button", { type: "button", class: "primary" }), text: (n) => `Import ${count(n)}`, async work(picked) {
          const sum = { added: 0, updated: 0, unchanged: 0 };
          for (let i = 0; i < picked.length; i += PAGE) {
            const part = await api.importLetterboxd(picked.slice(i, i + PAGE).map((row) => row.movie));
            for (const key of Object.keys(sum)) sum[key] += part[key];
          }
          found.replaceChildren();
          onImported();
          say(`Done. ${count(sum.added)} added, ${sum.updated.toLocaleString()} updated, ${sum.unchanged.toLocaleString()} already here.`, "ok");
        },
      }] }).filter(Boolean));
    } catch (err) {
      const d = describeError(err);
      found.replaceChildren();
      say(`${d.title}: ${d.text}`, "err");
    } finally {
      choose.disabled = false;
    }
  });
  return [el("section", { class: "panel import-steps letterboxd-import" }, el("h2", {}, "Get your movies from Letterboxd"),
    el("ol", {}, ["On letterboxd.com, open Settings, then Data, and press “Export your data”.", "Choose the ZIP file below. You do not need to unpack it.", "Pick the movies to import."].map((step) => el("li", {}, step))),
    el("p", { class: "muted" }, "Watched movies become Finished, with your rating and the days you watched them. Your watchlist becomes Want to watch. A status or rating you set in 2LogIt stays as it is."),
    el("div", { class: "toolbar" }, choose)), note, found];
}

/** tab: "export", "import" or "sent" (the movies that are on Letterboxd already). */
export function letterboxd(container, tab = "export") {
  markNav("video");
  const back = el("button", { type: "button", class: "back-button", onclick: () => navigate("video") }, icon("left"), "Shows and movies");
  const view = mountView(container, { title: "Letterboxd", back, async load(out) {
    const [ready, done] = await Promise.all([all(false), all(true)]);
    const number = (list) => ` (${list.length.toLocaleString()})`;
    const tabs = [["export", `Export${number(ready)}`], ["import", "Import"], ["sent", `On Letterboxd${number(done)}`]].map(([id, label]) => el("button", { type: "button", "aria-pressed": String(id === tab), onclick: () => {
      if (id !== tab) navigate("letterboxd", id);
    } }, label));
    // The message about what was imported stays; only the numbers change.
    const recount = () => Promise.all([all(false), all(true)]).then(([now, there]) => {
      tabs[0].textContent = `Export${number(now)}`;
      tabs[2].textContent = `On Letterboxd${number(there)}`;
    }).catch(() => {});
    const content = tab === "import" ? importTab(recount) : tab === "sent" ? sentTab(done, () => view) : exportTab(ready, () => view);
    out.append(...[el("div", { class: "wall-tools" }, el("div", { class: "tabs", role: "group", "aria-label": "Show" }, tabs)), ...content].filter(Boolean));
  } });
}
