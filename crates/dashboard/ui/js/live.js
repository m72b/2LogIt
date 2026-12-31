// The card at the bottom of the sidebar: whether 2LogIt is recording, what is
// playing, and a button to pause or go on.
import { api, describeError } from "./api.js";
import { el } from "./dom.js";
import { icon } from "./icons.js";
import { PAUSE_CHOICES, onTracking, pauseEnd, refreshPause, setPause } from "./pause.js";

const EVERY_MS = 15_000;

export function liveCard(card) {
  const state = el("small", { class: "muted" });
  const name = el("strong", { dir: "auto" });
  const button = el("button", { type: "button", class: "live-button" });
  const menu = el("div", { class: "live-menu", hidden: true });
  let tracking = { running: false, until: null };

  const failed = (err) => { name.textContent = describeError(err).title; };
  const change = async (minutes) => {
    const inMenu = menu.contains(document.activeElement);
    menu.hidden = true;
    button.setAttribute("aria-expanded", "false");
    button.disabled = true;
    try {
      await setPause(minutes);
    } catch (err) {
      failed(err);
    } finally {
      button.disabled = false;
      if (inMenu) button.focus();
    }
  };
  document.addEventListener("click", (event) => {
    if (menu.hidden || card.contains(event.target)) return;
    menu.hidden = true;
    button.setAttribute("aria-expanded", "false");
  });
  button.addEventListener("click", () => {
    if (tracking.until) {
      change(null);
      return;
    }
    menu.hidden = !menu.hidden;
    button.setAttribute("aria-expanded", String(!menu.hidden));
    if (!menu.hidden) menu.querySelector("button").focus();
  });
  menu.append(el("small", { class: "muted" }, "Pause for"),
    ...PAUSE_CHOICES.map(([minutes, label]) => el("button", { type: "button", onclick: () => change(minutes) }, label)));
  card.addEventListener("keydown", (event) => {
    if (event.key !== "Escape" || menu.hidden) return;
    menu.hidden = true;
    button.setAttribute("aria-expanded", "false");
    button.focus();
  });
  card.append(menu, el("span", { class: "live-dot", "aria-hidden": "true" }), el("span", { class: "live-text", role: "status" }, state, name), button);

  async function playing() {
    if (!tracking.running || tracking.until || document.hidden) return;
    let current = null;
    try {
      current = (await api.mediaStatus()).now_playing.find((item) => item.playing);
    } catch {} // the card still says whether 2LogIt records
    if (tracking.running && !tracking.until) name.textContent = current?.name || "This PC";
  }

  onTracking((now) => {
    tracking = now;
    card.dataset.state = now.until ? "paused" : now.running ? "recording" : "off";
    state.textContent = now.until ? "Tracking paused" : now.running ? "Recording" : "Not recording";
    name.textContent = now.until ? `Until ${pauseEnd(now.until)}` : now.running ? name.textContent || "This PC" : "The engine is not running";
    if (now.running && !now.until && /^Until |^The engine/.test(name.textContent)) name.textContent = "This PC";
    button.hidden = !now.running;
    const label = now.until ? "Resume tracking" : "Pause tracking";
    button.setAttribute("aria-label", label);
    button.title = label;
    if (now.until) button.removeAttribute("aria-expanded");
    else button.setAttribute("aria-expanded", String(!menu.hidden));
    button.replaceChildren(icon(now.until ? "play" : "pause"));
    playing();
  });
  setInterval(playing, EVERY_MS);
  refreshPause();
}
