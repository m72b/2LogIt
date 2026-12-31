import { cover, coverOf, withCredit } from "../covers.js";
import { el } from "../dom.js";
import { formatDuration, formatTime } from "../format.js";
import { groupedActivity, mergeIntervals } from "./activity-data.js";

const key = (value) => value.trim().normalize().toLowerCase();
const applicationNames = new Map([
  ["Windows Terminal Host", "Windows Terminal"],
  ["SnippingTool.exe", "Snipping Tool"],
]);

export function activityEntries(spans, from, to) {
  const groups = groupedActivity(spans, from, to, { separateAlbums: true });
  const albumArtists = new Map();
  for (const group of groups) {
    const { span } = group;
    if (span.effective_subject_kind !== "music_track") continue;
    const name = span.effective_subject_name || "";
    const split = name.indexOf(" - ");
    group.artist = span.track_artist?.trim() || (split > 0 ? name.slice(0, split).trim() : "");
    group.album = span.track_album?.trim() || "";
    group.title = split > 0 && key(name.slice(0, split)) === key(group.artist) ? name.slice(split + 3) : name;
    if (group.album && group.artist) {
      const album = key(group.album);
      if (!albumArtists.has(album)) albumArtists.set(album, new Map());
      albumArtists.get(album).set(key(group.artist), group.artist);
    }
  }
  const entries = [];
  const collections = new Map();
  for (const group of groups) {
    if (!group.artist && !group.album) {
      entries.push(group);
      continue;
    }
    const knownArtists = albumArtists.get(key(group.album));
    const byAlbum = knownArtists?.size > 1 || (!group.artist && !knownArtists);
    const name = byAlbum ? group.album : group.artist || knownArtists.values().next().value;
    const id = (byAlbum ? "album:" : "artist:") + key(name);
    if (!collections.has(id)) {
      const collection = { name, byAlbum, tracks: [] };
      collections.set(id, collection);
      entries.push(collection);
    }
    collections.get(id).tracks.push(group);
  }
  return entries;
}

function summary(name, count, duration, item) {
  return el("summary", {}, item ? cover(item, { shape: "square" }) : null, el("strong", { dir: "auto" }, name),
    el("small", { class: "muted" }, count), el("span", { class: "mono" }, formatDuration(duration)));
}

function sessionDetails({ span, intervals, duration }, label) {
  const list = el("ul", { class: "interval-list" });
  let name = span.effective_subject_name || "Unknown activity";
  if (span.effective_subject_kind === "application") {
    name = applicationNames.get(name) || name.replace(/\.exe$/i, "");
  }
  const details = el("details", {}, summary(label || name,
    intervals.length === 1 ? "1 session" : intervals.length + " sessions", duration, label ? null : coverOf(span)), list);
  details.addEventListener("toggle", () => {
    if (!details.open || list.childElementCount) return;
    for (const [start, end] of intervals) {
      const first = formatTime(start);
      const last = formatTime(end);
      list.append(el("li", {}, first + " – " + (first.slice(0, 10) === last.slice(0, 10) ? last.slice(11) : last)));
    }
  });
  return details;
}

export function activityList(entries, emptyMessage) {
  if (!entries.length) return el("p", { class: "muted" }, emptyMessage);
  return withCredit(el("div", { class: "grouped-activity" }, entries.map(entry => {
    if (!entry.tracks) return sessionDetails(entry);
    const intervals = mergeIntervals(entry.tracks.flatMap(track => track.intervals));
    const duration = intervals.reduce((total, [start, end]) => total + end - start, 0);
    const tracks = el("div", { class: "activity-tracks" });
    const details = el("details", {}, summary(entry.name,
      entry.tracks.length === 1 ? "1 track" : entry.tracks.length + " tracks", duration, entry.byAlbum ? coverOf(entry.tracks[0].span) : { kind: "artist", name: entry.name }), tracks);
    details.addEventListener("toggle", () => {
      if (!details.open || tracks.childElementCount) return;
      for (const track of entry.tracks) {
        const context = entry.byAlbum ? track.artist : track.album;
        tracks.append(sessionDetails(track, [track.title, context].filter(Boolean).join(" · ")));
      }
    });
    return details;
  })));
}
