// The "Look up online covers" choice: kept by this dashboard, off until the
// user turns it on. It covers every page, so the earlier choice (four cards on
// the Overview) is not carried over: it was given for less.

import { api } from "../api.js";
import { el } from "../dom.js";

// Renamed whenever the question covers more, so that it is asked again.
const PREFERENCE = "2logit.covers.online.2";
const DISCLOSURE = "2LogIt looks up what is on screen by its name: shows and movies at Stremio's catalog, Wikidata and Apple, games at Steam and Wikidata, songs at Deezer and Apple, artists at Deezer, Wikipedia and Wikidata, apps and websites at Wikidata. " +
  "Pictures come from these services, Wikimedia and MetaHub. They receive the names and your IP address, but never when or for how long you played, watched or used something. The pictures are kept on this PC; turning this off removes them.";
let choice = null; // null: not asked yet
try {
  choice = localStorage.getItem(PREFERENCE);
} catch {}

export const onlineArtworkEnabled = () => choice === "enabled";

function choose(enabled) {
  choice = enabled ? "enabled" : "disabled";
  try {
    localStorage.setItem(PREFERENCE, choice);
  } catch {}
  if (!enabled) api.forgetPictures().catch(() => {});
}

/** The question on Home, until it was answered; null afterwards. */
export function coversQuestion(onAnswer) {
  if (choice !== null) return null;
  const answer = (enabled) => {
    choose(enabled);
    node.remove();
    onAnswer(enabled);
  };
  const node = el("section", { class: "covers-question", "aria-label": "Online covers" },
    el("div", {}, el("h2", {}, "Show covers for your shows, movies, games and music?"), el("p", { class: "muted" }, DISCLOSURE)),
    el("div", { class: "toolbar" },
      el("button", { type: "button", class: "primary", onclick: () => answer(true) }, "Show covers"),
      el("button", { type: "button", onclick: () => answer(false) }, "Not now")));
  return node;
}

export function onlineArtworkSection() {
  const toggle = el("input", { type: "checkbox", id: "online-artwork", checked: onlineArtworkEnabled(), "aria-describedby": "online-artwork-disclosure" });
  toggle.addEventListener("change", () => choose(toggle.checked));
  return [
    el("h2", {}, "Covers"),
    el("label", { class: "field check switch", for: "online-artwork" }, toggle, el("span", {}, "Look up online covers")),
    el("p", { id: "online-artwork-disclosure", class: "muted" }, DISCLOSURE),
  ];
}
