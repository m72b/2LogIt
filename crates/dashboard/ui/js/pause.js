import { api, describeError } from "./api.js";
import { el } from "./dom.js";
import { formatTime } from "./format.js";

const CHOICES = [[15, "15 minutes"], [60, "1 hour"], [240, "4 hours"]];
const box = document.getElementById("pause-status");
let timer = null;
let known; // the end of the pause as last seen
let listener = null;

export const pauseEnd = (ms) => formatTime(ms).slice(11, 16);

/** Settings: run fn(until) when a pause begins, changes or ends. */
export function onPauseChange(fn) {
  listener = fn;
}

/** Show "Tracking paused until ..." with a Resume button in the sidebar. */
function showPause(end) {
  const until = end ?? null;
  if (until !== known) {
    known = until;
    listener?.(until);
  }
  if (!box) return;
  clearTimeout(timer);
  box.hidden = !until;
  if (!until) {
    box.replaceChildren();
    return;
  }
  const text = el("span", {}, `Tracking paused until ${pauseEnd(until)}`);
  const resume = el("button", { type: "button" }, "Resume");
  resume.addEventListener("click", async () => {
    resume.disabled = true;
    try {
      showPause((await api.setPause(null)).paused_until_ms);
    } catch (err) {
      resume.disabled = false;
      text.textContent = describeError(err).title;
    }
  });
  box.replaceChildren(text, resume);
  // The engine looks every 30 s whether the pause is over.
  timer = setTimeout(refreshPause, Math.max(5000, until - Date.now() + 5000));
}

/** Called on every view switch and when the window gets the focus. */
export async function refreshPause() {
  try {
    showPause((await api.status()).paused_until_ms);
  } catch {
    showPause(null); // engine not running
  }
}

/** Settings: pause for a fixed time, or resume. onDone(text) / onError(err). */
export function pauseControls(until, onDone, onError) {
  const choices = until ? [[null, "Resume tracking"]] : CHOICES;
  const nodes = choices.map(([minutes, label]) => {
    const button = el("button", { type: "button", class: minutes === null ? "primary" : "" }, label);
    button.addEventListener("click", async () => {
      for (const n of nodes) n.disabled = true;
      try {
        const end = (await api.setPause(minutes)).paused_until_ms;
        showPause(end);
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
        "Services you connected, such as Spotify, Trakt or Game Lobby, keep their own history, so what they saw can still be added later.",
    ),
  ];
}
