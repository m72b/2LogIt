// The "Look up online artwork" choice: kept by this dashboard, off by default,
// used by the Overview cards.

import { el } from "../dom.js";

const PREFERENCE = "2logit.overview.onlineArtwork";
let enabled = false;
try {
  enabled = localStorage.getItem(PREFERENCE) === "enabled";
} catch {}

export const onlineArtworkEnabled = () => enabled;

export function onlineArtworkSection() {
  const toggle = el("input", { type: "checkbox", id: "online-artwork", checked: enabled, "aria-describedby": "online-artwork-disclosure" });
  toggle.addEventListener("change", () => {
    enabled = toggle.checked;
    try {
      localStorage.setItem(PREFERENCE, enabled ? "enabled" : "disabled");
    } catch {}
  });
  return [
    el("h2", {}, "Overview pictures"),
    el("label", { class: "field check switch", for: "online-artwork" }, toggle, el("span", {}, "Look up online artwork")),
    el("p", { id: "online-artwork-disclosure", class: "muted" }, "This sends app, website, artist, game, movie and show names to Wikidata, artist names to Deezer and Wikipedia, and artist, track, movie and show names to Apple. Artwork downloads send image identifiers to Wikimedia, Deezer, Apple, Steam or MetaHub. These services receive your IP address."),
  ];
}
