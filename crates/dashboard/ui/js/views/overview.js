import { el } from "../dom.js";
import { api } from "../api.js";
import { formatDuration, humanize } from "../format.js";
import { calendarActivity, dailyActivity, dateKey, groupedActivity, heatLevel, mergeIntervals, spansBetween } from "./activity-data.js";
import { mountView } from "../view.js";

import { activityEntries, activityList } from "./activity-list.js";

const kinds = {
  application: "Apps & sites",
  website: "Apps & sites",
  game: "Games",
  artist: "Music",
  music_album: "Music",
  music_track: "Music",
  movie: "Shows & movies",
  tv_show: "Shows & movies",
  tv_episode: "Shows & movies",
  video: "Other media",
  podcast: "Other media",
  podcast_episode: "Other media",
  audiobook: "Other media",
  custom: "My activities",
};

const artworkPreference = "2logit.overview.onlineArtwork";
let artworkEnabled = false;
try {
  artworkEnabled = localStorage.getItem(artworkPreference) === "enabled";
} catch {}

function activityType(span) {
  return kinds[span.effective_subject_kind] || humanize(span.kind);
}

async function wallArtwork(item, allowOnline) {
  const { name, subjectId, subjectKind } = item;
  const search = Array.from(name).slice(0, 100).join("");
  if (subjectKind === "game") {
    if (!item.fromGameLobby && !allowOnline()) return null;
    const page = await api.games({ search, limit: 500, offset: 0 });
    const game = page.items.find((row) => row.subject_id === subjectId);
    if (game && item.fromGameLobby) {
      const cover = await api.gameLobbyCover(game.canonical_key);
      if (cover) return cover;
    }
    const steamId = game?.canonical_key.match(/^steam:([0-9]+)$/)?.[1];
    return allowOnline() ? api.artwork("game", name, null, steamId) : null;
  }
  if (subjectKind === "application") {
    const page = await api.subjects({ search, limit: 500, offset: 0 });
    const subject = page.items.find((row) => row.id === subjectId);
    if (subject) {
      const icon = await api.runningAppIcon(subject.canonical_key.replace(/^exe:/, ""));
      if (icon) return icon;
    }
  }
  if (subjectKind === "music_track" && subjectId != null) {
    // Local and free of network access, so it ignores the online-artwork switch.
    // An older engine without the command, or any failure, falls through quietly.
    try {
      const cover = await api.songCover(subjectId);
      if (cover?.data_uri?.startsWith("data:image/")) return { url: cover.data_uri, source: cover.source };
    } catch {}
  }
  if (!allowOnline()) return null;
  switch (subjectKind) {
    case "application": return api.artwork("app", name);
    case "website": return api.artwork("website", name);
    case "artist": return api.artwork("artist", name);
    case "movie": return api.artwork("movie", name);
    case "tv_show": return api.artwork("show", name);
    case "music_track": {
      const artist = item.artist?.trim();
      if (!artist) return null;
      const prefix = artist + " - ";
      const track = name.slice(0, prefix.length).toLowerCase() === prefix.toLowerCase()
        ? name.slice(prefix.length) : name;
      return api.artwork("music", track, artist);
    }
    default: return null;
  }
}

function wallCard(title, item, allowOnline, modifier) {
  const caption = el("span", { class: "wall-art-caption" }, item ? item.type : "2LogIt");
  const art = el("div", { class: "wall-art" }, el("span", { class: "wall-fallback", "aria-hidden": "true" }, item?.type === "Music" ? "♫" : item?.type === "Games" ? "⌘" : item?.type === "Shows & movies" ? "▶" : "▦"), caption);
  const meta = el("div", { class: "wall-meta" }, el("span", { class: "mono" }, item ? formatDuration(item.duration) : "—"), el("span", { class: "muted" }, item ? `${item.sessions} sessions` : "Your activity appears here"));
  if (item) {
    wallArtwork(item, allowOnline).then((found) => {
      const url = typeof found === "string" ? found : found?.url;
      if (!url?.startsWith("data:image/")) return;
      const spotify = found?.source === "spotify";
      const image = el("img", { class: "wall-image", alt: "", loading: "lazy" });
      image.addEventListener("load", () => {
        art.classList.add("has-image");
        if (spotify) {
          // Spotify artwork is shown whole, with nothing laid over it and a credit beside it.
          art.classList.add("wall-art-whole");
          caption.remove();
          meta.append(el("span", { class: "muted" }, item.type), el("span", { class: "wall-credit" }, "Cover from Spotify"));
        }
        const card = art.closest(".wall-card");
        const ratio = image.naturalWidth / image.naturalHeight;
        if (card && Number.isFinite(ratio)) {
          card.style.setProperty("--cover-width", Math.min(16, Math.max(5, ratio * 10)) + "rem");
        }
      });
      image.addEventListener("error", () => image.remove());
      image.src = url;
      art.prepend(image);
    }).catch(() => {});
  }
  return el("article", { class: `wall-card ${modifier || ""}` },
    art,
    el("div", { class: "wall-copy" }, el("p", { class: "eyebrow" }, title), el("h2", {}, item ? item.name : "Waiting for activity"),
      meta),
  );
}

const heatHours = [0, 6, 12, 18];
const hourRange = (hour) => String(hour).padStart(2, "0") + "–" + String(hour + 6).padStart(2, "0");
const shortDay = new Intl.DateTimeFormat(undefined, { weekday: "short" });

function weeklyHeatmap(weekDate, groups) {
  const intervals = mergeIntervals(groups.flatMap((group) => group.intervals));
  const columns = [el("div", { class: "week-heat-day week-heat-hours" },
    el("small", {}, "Hours"),
    heatHours.map((hour) => el("small", { class: "week-heat-cell" }, hourRange(hour))),
  )];
  for (let i = 0; i < 7; i++) {
    const date = weekDate(i);
    const hourOnDate = (hour) => +new Date(date.getFullYear(), date.getMonth(), date.getDate(), hour);
    columns.push(el("div", { class: "week-heat-day" },
      el("small", {}, shortDay.format(date)),
      heatHours.map((hour) => {
        const from = hourOnDate(hour);
        const to = hourOnDate(hour + 6);
        const total = intervals.reduce((ms, [start, end]) => ms + Math.max(0, Math.min(end, to) - Math.max(start, from)), 0);
        const minutes = Math.floor(total / 60000);
        const hours = Math.floor(minutes / 60);
        const value = !total ? "—" : !minutes ? "<1m" : !hours ? minutes + "m" : hours + "h";
        const label = date.toLocaleDateString() + ", " + hourRange(hour) + ", " + formatDuration(total);
        return el("span", {
          class: "week-heat-cell heatmap-cell heat-" + heatLevel(total),
          title: label,
          role: "img",
          "aria-label": label,
        }, value);
      }),
    ));
  }
  return el("div", { class: "report-heatmap mini-heatmap", role: "group", "aria-label": "Activity by day and time" }, columns);
}

export function overview(container) {
  mountView(container, { title: "Overview", async load(out) {
    const now = new Date();
    const todayStart = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
    const weekDate = (offset) => new Date(now.getFullYear(), now.getMonth(), now.getDate() - 6 + offset);
    const weekStart = weekDate(0).getTime();
    const spans = calendarActivity(await spansBetween(weekStart, now.getTime()))
      .filter((span) => span.kind !== "app_running");
    const days = dailyActivity(spans, weekStart, now.getTime());
    const todayTotal = days.get(dateKey(now)) || 0;
    const weekTotal = [...days.values()].reduce((sum, ms) => sum + ms, 0);
    const activeDays = days.size;
    const groups = groupedActivity(spans, weekStart, now.getTime());
    const todaySessions = groups.reduce((sum, group) => sum + group.intervals.filter(([, end]) => end > todayStart).length, 0);
    const ranked = groups.map(({ span, intervals, duration, fromGameLobby }) => {
      const type = activityType(span);
      return { type, duration, fromGameLobby, sessions: intervals.length, name: span.effective_subject_name,
        subjectId: span.effective_subject_id, subjectKind: span.effective_subject_kind, artist: span.track_artist };
    }).sort((a, b) => b.duration - a.duration);
    const topByType = (type) => ranked.find((item) => item.type === type);
    const top = ranked[0];
    const bars = [];
    for (let i = 0; i < 7; i++) {
      const date = weekDate(i);
      const total = days.get(dateKey(date)) || 0;
      const max = Math.max(1, ...days.values());
      bars.push(el("div", { class: "week-bar-column", title: `${date.toLocaleDateString()} · ${formatDuration(total)}` },
        el("span", { class: "week-bar-track" }, el("span", { class: `week-bar heat-${heatLevel(total)}`, style: `height:${Math.max(total ? 8 : 2, (total / max) * 100)}%` })),
        el("span", { class: "week-bar-label" }, shortDay.format(date)),
      ));
    }
    const recent = activityEntries(spans, weekStart, now.getTime()).slice(0, 6);
    const wall = el("section", { class: "image-wall" });
    let wallGeneration = 0;
    function renderWall() {
      const generation = ++wallGeneration;
      const allowOnline = () => artworkEnabled && generation === wallGeneration;
      wall.replaceChildren(
        wallCard("Top app or site", topByType("Apps & sites"), allowOnline, "wall-card-wide"),
        wallCard("Top game", topByType("Games"), allowOnline),
        wallCard("Top music", topByType("Music"), allowOnline),
        wallCard("Top shows and media", topByType("Shows & movies") || topByType("Other media"), allowOnline),
      );
    }
    const artworkToggle = el("input", { type: "checkbox", checked: artworkEnabled, "aria-describedby": "overview-artwork-disclosure" });
    artworkToggle.addEventListener("change", () => {
      artworkEnabled = artworkToggle.checked;
      try {
        localStorage.setItem(artworkPreference, artworkEnabled ? "enabled" : "disabled");
      } catch {}
      renderWall();
    });
    renderWall();
    out.append(
      el("section", { class: "overview-intro" }, el("h2", {}, "A week at a glance"),
        el("button", { type: "button", class: "text-button", onclick: () => document.querySelector('[data-view="reports"]').click() }, "View reports →")),
      el("section", { class: "metric-grid" },
        el("article", { class: "metric-card metric-card-featured" }, el("span", { class: "metric-label" }, "Tracked time today"), el("strong", { class: "metric-value mono" }, formatDuration(todayTotal)), el("span", { class: "metric-foot" }, `${todaySessions} sessions recorded`)),
        el("article", { class: "metric-card" }, el("span", { class: "metric-label" }, "This week"), el("strong", { class: "metric-value mono" }, formatDuration(weekTotal)), el("span", { class: "metric-foot" }, `${activeDays} active days`)),
        el("article", { class: "metric-card" }, el("span", { class: "metric-label" }, "Most active"), el("strong", { class: "metric-value metric-value-text" }, top?.name || "—"), el("span", { class: "metric-foot" }, top ? formatDuration(top.duration) : "Waiting for activity")),
      ),
      el("div", { class: "dashboard-grid" },
        el("section", { class: "surface-card week-card" }, el("div", { class: "section-heading" }, el("div", {}, el("p", { class: "eyebrow" }, "Activity rhythm"), el("h2", {}, "Last 7 days")), el("span", { class: "mono muted" }, formatDuration(weekTotal))), el("div", { class: "week-bars" }, bars)),
        el("section", { class: "surface-card mini-heatmap-card" }, el("div", { class: "section-heading" }, el("div", {}, el("h2", {}, "Weekly heatmap")), el("button", { type: "button", class: "text-button", onclick: () => document.querySelector('[data-view="calendar"]').click() }, "Open calendar →")), weeklyHeatmap(weekDate, groups), el("div", { class: "heatmap-legend" }, "Less", ...[1, 2, 3, 4].map((level) => el("span", { class: `heatmap-cell heat-${level}` })), "More")),
        el("section", { class: "surface-card recent-card" },
          el("label", {}, artworkToggle, " Look up online artwork"),
          el("p", { id: "overview-artwork-disclosure", class: "muted" }, "This sends app, website, artist, game, movie and show names to Wikidata, artist names to Deezer and Wikipedia, and artist, track, movie and show names to Apple. Artwork downloads send image identifiers to Wikimedia, Deezer, Apple, Steam or MetaHub. These services receive your IP address."),
        ),
        wall,
        el("details", { class: "surface-card recent-card" }, el("summary", {}, "Recent activity", el("small", { class: "muted" }, `${recent.length} recently active`)), activityList(recent, "Your recent activity will appear here.")),
      ),
    );
  }});
}
