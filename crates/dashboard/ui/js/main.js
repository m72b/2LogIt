import { api } from "./api.js";
import { overview } from "./views/overview.js";
import { books } from "./views/books.js";
import { games } from "./views/games.js";
import { media } from "./views/media.js";
import { library, titlePage } from "./views/library.js";
import { letterboxd } from "./views/letterboxd.js";
import { listImport } from "./views/list-import.js";
import { el } from "./dom.js";
import { icon } from "./icons.js";
import { liveCard } from "./live.js";
import { setNavigator } from "./navigate.js";
import { refreshGamesBadge } from "./nav-badge.js";
import { refreshPause } from "./pause.js";
import { totals } from "./views/totals.js";
import { history } from "./views/history.js";
import { spans, spanSelection } from "./views/spans.js";
import { subjects } from "./views/subjects.js";
import { devices, sources } from "./views/simple.js";
import { categories } from "./views/categories.js";
import { importPage } from "./views/import-page.js";
import { openSettings, settings } from "./views/settings.js";
import { calendar } from "./views/calendar.js";
import { startUpdates } from "./views/updates.js";
import { reports } from "./views/reports.js";
import { focusTitle } from "./view.js";
import { windowBar } from "./window-bar.js";

const views = {
  overview, history, calendar, reports, games, books, media, totals,
  video: (target) => library(target, "video"), music: (target) => library(target, "music"), title: titlePage, letterboxd, "list-import": listImport, import: importPage,
  spans, subjects, devices, sources, categories, settings,
};
// Pages that share one sidebar entry, as tabs above the page.
const TABS = {
  reports: [["reports", "Overview"], ["media", "Media by day"], ["totals", "Totals"]],
  settings: [["settings", "Preferences"], ["categories", "Categories"], ["devices", "Devices"]],
};
const technicalViews = { spans: "Spans", subjects: "Subjects", sources: "Sources" };
const container = document.getElementById("view");
const tabs = document.getElementById("view-tabs");
const buttons = [...document.querySelectorAll("#nav button[data-view]")];
for (const b of buttons) b.prepend(icon(b.dataset.icon));

function mark(active) {
  for (const b of buttons) {
    const current = b.dataset.view === active;
    b.classList.toggle("active", current);
    if (current) b.setAttribute("aria-current", "page");
    else b.removeAttribute("aria-current");
  }
}

function show(name, arg) {
  if (!Object.hasOwn(views, name)) name = "overview";
  const group = Object.keys(TABS).find((key) => TABS[key].some(([view]) => view === name));
  if (name !== "title") mark(Object.hasOwn(technicalViews, name) ? "settings" : group || name);
  tabs.hidden = !group;
  tabs.replaceChildren(...(group ? TABS[group] : []).map(([view, label]) => el("button", {
    type: "button", "aria-pressed": String(view === name), onclick: () => show(view),
  }, label)));
  const inside = container.contains(document.activeElement);
  window.scrollTo(0, 0);
  container.className = "";
  container.replaceChildren();
  if (name === "settings") settings(container, Object.entries(technicalViews), (view) => {
    show(view);
  });
  else views[name](container, arg);
  if (inside) focusTitle(container);
  refreshGamesBadge();
  refreshPause();
}

setNavigator(show, mark);
for (const b of buttons) b.addEventListener("click", () => {
  show(b.dataset.view);
});

windowBar();
liveCard(document.getElementById("live"));
// The tray menu can pause tracking while the window is open.
window.addEventListener("focus", refreshPause);

startUpdates(() => {
  openSettings("general");
  show("settings");
});

// Optional dev-only start view (TWOLOGIT_DASHBOARD_VIEW), used for screenshots.
api.initialView().then(
  (v) => {
    const [name, arg] = (v || "overview").split(":");
    if (name === "spans" && /^\d+$/.test(arg || "")) spanSelection.select(Number(arg));
    show(name);
  },
  () => show("overview"),
);
