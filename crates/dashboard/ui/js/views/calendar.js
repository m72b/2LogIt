import { api, describeError } from "../api.js";
import { cover } from "../covers.js";
import { el } from "../dom.js";
import { formatDuration, formatHours } from "../format.js";
import { calendarActivity, dailyTotals, dateKey, dayFill, dayLevel, spansBetween, spansByMonth } from "./activity-data.js";
import { activityEntries, activityList } from "./activity-list.js";
import { openCalendarExport } from "./calendar-export.js";
import { openYearReview } from "./year-review.js";
import { mountView } from "../view.js";

const today = new Date();
let selected = new Date(today.getFullYear(), today.getMonth(), today.getDate());
let period = "Month";
const periods = ["Week", "Month", "Year"];
const weekdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const addDays = (date, n) => new Date(date.getFullYear(), date.getMonth(), date.getDate() + n);

function bounds(date, mode) {
  const y = date.getFullYear(), m = date.getMonth();
  if (mode === "Week") {
    const start = addDays(date, -date.getDay());
    return [start, addDays(start, 7)];
  }
  if (mode === "Year") return [new Date(y, 0, 1), new Date(y + 1, 0, 1)];
  return [new Date(y, m, 1), new Date(y, m + 1, 1)];
}

/** Up to three covers per day: the games, shows and movies with the most time. */
async function dayCovers(start, end, cellOf) {
  const range = { from_ms: +start, to_ms: +end };
  const [games, media] = await Promise.all([
    api.gamesDaily({ ...range, subject_id: null }).catch(() => ({ rows: [] })),
    api.mediaDaily({ ...range, media_types: ["show", "movie"], service: null }).catch(() => ({ rows: [] })),
  ]);
  const days = new Map();
  for (const row of [...games.rows.map((game) => ({ ...game, subject_kind: "game" })), ...media.rows]) {
    if (!days.has(row.local_date)) days.set(row.local_date, []);
    days.get(row.local_date).push(row);
  }
  for (const [key, rows] of days) {
    const holder = cellOf.get(key)?.querySelector(".calendar-day-covers");
    if (!holder) continue;
    rows.sort((a, b) => b.total_ms - a.total_ms);
    holder.append(...rows.slice(0, 3).map((row) => cover({ kind: row.subject_kind, name: row.name, id: row.subject_id })));
  }
}

export function calendar(container) {
  let view;
  const buttons = periods.map((mode) => el("button", {
    type: "button", class: "report-tab", role: "tab", id: "calendar-tab-" + mode, "aria-controls": "calendar-period",
    onclick: () => { period = mode; view.reload(); },
  }, mode));
  const tabs = el("div", { class: "calendar-tabs", role: "tablist", "aria-label": "Calendar period",
    onkeydown: (event) => {
      const i = buttons.indexOf(event.target);
      const next = { ArrowLeft: (i + 2) % 3, ArrowRight: (i + 1) % 3, Home: 0, End: 2 }[event.key];
      if (next === undefined) return;
      event.preventDefault();
      buttons[next].focus();
      buttons[next].click();
    },
  }, buttons);

  function move(n) {
    if (period === "Week") selected = addDays(selected, n * 7);
    else {
      const offset = period === "Month" ? n : 12 * n;
      const last = new Date(selected.getFullYear(), selected.getMonth() + offset + 1, 0);
      selected = new Date(last.getFullYear(), last.getMonth(), Math.min(selected.getDate(), last.getDate()));
    }
    view.reload();
  }

  view = mountView(container, { title: "Calendar", async load(out) {
    const mode = period;
    const chosen = selected;
    const [start, end] = bounds(chosen, mode);
    for (const button of buttons) {
      const active = mode === button.textContent;
      button.classList.toggle("active", active);
      button.setAttribute("aria-selected", String(active));
      button.tabIndex = active ? 0 : -1;
    }
    const days = await dailyTotals(+start, +end, "calendar");
    const yearView = mode === "Year";
    const weekView = mode === "Week";
    const title = yearView ? String(start.getFullYear()) : mode === "Month"
      ? start.toLocaleDateString(undefined, { month: "long", year: "numeric" })
      : new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric", year: "numeric" }).formatRange(start, addDays(end, -1));
    const controls = el("div", { class: "calendar-controls" },
      el("button", { type: "button", "aria-label": "Previous " + mode, onclick: () => move(-1) }, "‹"),
      el("button", { type: "button", "aria-label": "Next " + mode, onclick: () => move(1) }, "›"));
    const exportStatus = el("p", { class: "muted", role: "status", hidden: true });
    // Loads the games and media of the period and opens a window with them.
    async function openWith(open) {
      exportButton.disabled = reviewButton.disabled = true;
      exportStatus.hidden = false;
      exportStatus.textContent = "Loading highlights…";
      try {
        const spans = await spansByMonth(start, end, ["media_playback", "game_session"], (month) => {
          if (yearView) exportStatus.textContent = "Loading " + month.toLocaleDateString(undefined, { month: "long" }) + "…";
        });
        if (!exportButton.isConnected) return;
        const problem = await open(spans);
        exportStatus.hidden = !problem;
        exportStatus.textContent = problem || "";
      } catch (error) {
        exportStatus.textContent = describeError(error).text;
      } finally {
        exportButton.disabled = reviewButton.disabled = false;
      }
    }
    const exportButton = el("button", { type: "button", onclick: () => openWith((spans) => {
      openCalendarExport(container, { mode, start, end, title, spans, days, onclosed: () => exportButton.focus() });
    }) }, "Export image");
    const reviewButton = el("button", { type: "button", hidden: !yearView, onclick: () => openWith(async (spans) => {
      const shown = await openYearReview(container, { start, end, spans, days, stillWanted: () => exportButton.isConnected, onclosed: () => reviewButton.focus() });
      return shown ? "" : "Nothing was recorded in " + title + ".";
    }) }, "Year in review");
    const detail = el("section", { class: "day-detail" });
    let activeCell;
    let dayRequest = 0;
    async function showDay(date, cell) {
      if (activeCell === cell) return;
      const request = ++dayRequest;
      if (activeCell) {
        activeCell.classList.remove("is-selected");
        activeCell.setAttribute("aria-pressed", "false");
      }
      activeCell = cell;
      cell.classList.add("is-selected");
      cell.setAttribute("aria-pressed", "true");
      const activity = el("div", {}, el("p", { class: "muted", role: "status" }, "Loading activity…"));
      detail.replaceChildren(el("div", { class: "day-detail-head" },
        el("div", {}, el("p", { class: "eyebrow" }, "Selected day"), el("h2", {}, date.toLocaleDateString(undefined, { dateStyle: "full" }))),
        el("strong", { class: "mono day-total" }, formatDuration(days.get(dateKey(date)) || 0))),
        activity);
      try {
        const to = +addDays(date, 1);
        const spans = await spansBetween(+date, to);
        if (request !== dayRequest) return;
        const groups = activityEntries(calendarActivity(spans), +date, to);
        activity.replaceChildren(activityList(groups, "No activity recorded on this day."));
      } catch (error) {
        if (request === dayRequest) activity.replaceChildren(el("p", { class: "muted", role: "alert" }, describeError(error).text));
      }
    }
    const cellOf = new Map();
    const cells = mode === "Month" ? weekdays.map((day) => el("span", { class: "calendar-weekday" }, day)) : [];
    for (let i = 0; i < start.getDay(); i++) cells.push(el("span", { class: yearView ? "heatmap-cell is-empty" : "calendar-day is-empty" }));
    for (let date = start; date < end; date = addDays(date, 1)) {
      const key = dateKey(date);
      const total = days.get(key) || 0;
      const label = key + " · " + formatDuration(total);
      const cellClass = (weekView ? "calendar-bar-day" : yearView ? "heatmap-cell" : "calendar-day")
        + (yearView || weekView ? " heat-" + dayLevel(total) : "");
      const cell = el("button", { type: "button", class: cellClass,
        title: label, "aria-label": label, "aria-pressed": "false", onclick: () => { selected = date; showDay(date, cell); } });
      const height = dayFill(total) * 100 + "%";
      if (weekView) {
        cell.append(el("span", { class: "calendar-bar-track" },
          el("span", { class: "calendar-bar-fill", style: "height:" + height })),
          el("span", {}, weekdays[date.getDay()]), el("small", { class: "mono" }, formatDuration(total)));
      } else if (!yearView) {
        cell.append(
          el("span", { class: "calendar-day-head" }, el("strong", {}, String(date.getDate())), el("small", { class: "muted" }, total ? formatHours(total) : "")),
          el("span", { class: "calendar-day-covers" }),
        );
      }
      cells.push(cell);
      cellOf.set(key, cell);
      if (+date === +chosen) showDay(date, cell);
    }
    const grid = el("div", { class: weekView ? "calendar-week-chart" : yearView ? "year-heatmap" : "calendar-grid" }, cells);
    out.append(el("div", { role: "tabpanel", id: "calendar-period", class: mode === "Month" ? "calendar-split" : "", "aria-labelledby": "calendar-tab-" + mode },
      el("section", { class: "surface-card" }, el("div", { class: "section-heading" }, el("h2", {}, title),
        el("div", { class: "calendar-export-actions" }, controls, reviewButton, exportButton)),
        exportStatus,
        yearView ? el("div", { class: "year-heatmap-wrap" }, el("div", { class: "heatmap-weekdays" },
          weekdays.map((day, i) => el("span", {}, i % 2 ? day[0] : ""))), grid) : grid,
        yearView ? el("div", { class: "heatmap-legend" }, "Less", ...[1, 2, 3, 4].map((level) => el("span", { class: "heatmap-cell heat-" + level })), "More") : null),
      detail));
    if (mode === "Month") dayCovers(start, end, cellOf);
  }});
  container.querySelector(".view-head").after(tabs);
}
