import { api, describeError } from "./api.js";
import { el } from "./dom.js";
import { formatTime } from "./format.js";

export const PAUSE_CHOICES = [[15, "15 minutes"], [60, "1 hour"], [240, "4 hours"]];
let timer = null;
let known; // the end of the pause as last seen
let listener = null;
let card = () => {};

export const pauseEnd = (ms) => formatTime(ms).slice(11, 16);

/** Settings: run fn(until) when a pause begins, changes or ends. */
export function onPauseChange(fn) {
  listener = fn;
}

/** The sidebar card: run fn({running, until}) at every check. */
export function onTracking(fn) {
  card = fn;
}

function showPause(end, running = true) {
  const until = end ?? null;
  if (until !== known) {
    known = until;
    listener?.(until);
  }
  card({ running, until });
  clearTimeout(timer);
  if (!until) return;
  // The engine looks every 30 s whether the pause is over.
  timer = setTimeout(refreshPause, Math.max(5000, until - Date.now() + 5000));
}

/** Pause for some minutes, or go on (null). */
export async function setPause(minutes) {
  const end = (await api.setPause(minutes)).paused_until_ms;
  showPause(end);
  return end;
}

/** Called on every view switch and when the window gets the focus. */
export async function refreshPause() {
  try {
    showPause((await api.status()).paused_until_ms);
  } catch {
    showPause(null, false); // engine not running
  }
}

/** Settings: pause for a fixed time, or resume. onDone(text) / onError(err). */
export function pauseControls(until, onDone, onError) {
  const choices = until ? [[null, "Resume tracking"]] : PAUSE_CHOICES;
  const nodes = choices.map(([minutes, label]) => {
    const button = el("button", { type: "button", class: minutes === null ? "primary" : "" }, label);
    button.addEventListener("click", async () => {
      for (const n of nodes) n.disabled = true;
      try {
        const end = await setPause(minutes);
        onDone(end ? `Tracking is paused until ${pauseEnd(end)}.` : "Tracking is on again.");
      } catch (err) {
        onError(err);
      }
    });
    return button;
  });
  return [
    el("h3", {}, until ? `Paused until ${pauseEnd(until)}` : "Pause for"),
    el("div", { class: "toolbar" }, nodes),
    el(
      "p",
      { class: "muted" },
      "Nothing on this PC is recorded during a pause, except timers you started yourself. Tracking goes on by itself afterwards. " +
        "Services you connected, such as Spotify, Trakt or GameLobbies, keep their own history, so what they saw can still be added later.",
    ),
  ];
}
