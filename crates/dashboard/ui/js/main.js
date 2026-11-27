import { api } from "./api.js";
import { overview } from "./views/overview.js";
import { games } from "./views/games.js";
import { media } from "./views/media.js";
import { refreshGamesBadge } from "./nav-badge.js";
import { totals } from "./views/totals.js";
import { spans, spanSelection } from "./views/spans.js";
import { subjects } from "./views/subjects.js";
import { devices, sources, categories } from "./views/simple.js";
import { settings } from "./views/settings.js";

const views = { overview, games, media, totals, spans, subjects, devices, sources, categories, settings };
const container = document.getElementById("view");
const buttons = [...document.querySelectorAll("#nav button")];

function show(name) {
  if (!views[name]) name = "overview";
  for (const b of buttons) b.classList.toggle("active", b.dataset.view === name);
  container.className = "";
  container.replaceChildren();
  views[name](container);
  refreshGamesBadge();
}

for (const b of buttons) b.addEventListener("click", () => show(b.dataset.view));

// Optional dev-only start view (TWOLOGIT_DASHBOARD_VIEW), used for screenshots.
api.initialView().then(
  (v) => {
    const [name, arg] = (v || "overview").split(":");
    if (name === "spans" && /^\d+$/.test(arg || "")) spanSelection.select(Number(arg));
    show(name);
  },
  () => show("overview"),
);