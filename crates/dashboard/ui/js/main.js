import { api } from "./api.js";
import { overview } from "./views/overview.js";
import { games } from "./views/games.js";
import { media } from "./views/media.js";
import { refreshGamesBadge } from "./nav-badge.js";
import { refreshPause } from "./pause.js";
import { totals } from "./views/totals.js";
import { history } from "./views/history.js";
import { spans, spanSelection } from "./views/spans.js";
import { subjects } from "./views/subjects.js";
import { devices, sources } from "./views/simple.js";
import { categories } from "./views/categories.js";
import { openGeneralSettings, settings } from "./views/settings.js";
import { calendar } from "./views/calendar.js";
import { startUpdates } from "./views/updates.js";
import { reports } from "./views/reports.js";
import { windowBar } from "./window-bar.js";

const views = { overview, history, calendar, reports, games, media, totals, spans, subjects, devices, sources, categories, settings };
const technicalViews = { spans: "Spans", subjects: "Subjects", sources: "Sources" };
const container = document.getElementById("view");
const buttons = [...document.querySelectorAll("#nav button")];

function show(name) {
  if (!views[name]) name = "overview";
  const active = Object.hasOwn(technicalViews, name) ? "settings" : name;
  for (const b of buttons) {
    const current = b.dataset.view === active;
    b.classList.toggle("active", current);
    if (current) b.setAttribute("aria-current", "page");
    else b.removeAttribute("aria-current");
  }
  container.className = "";
  container.replaceChildren();
  if (name === "settings") settings(container, Object.entries(technicalViews), (view) => {
    show(view);
    const heading = container.querySelector("h1");
    heading.tabIndex = -1;
    heading.focus();
  });
  else views[name](container);
  refreshGamesBadge();
  refreshPause();
}

for (const b of buttons) b.addEventListener("click", () => show(b.dataset.view));

windowBar();
// The tray menu can pause tracking while the window is open.
window.addEventListener("focus", refreshPause);

startUpdates(() => {
  openGeneralSettings();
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
