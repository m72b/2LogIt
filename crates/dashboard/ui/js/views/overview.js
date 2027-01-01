// Home: what was watched last, this month's games, this week's music and apps,
// and today at a glance.
import { api } from "../api.js";
import { backdropOf, cover, coverOf, withCredit } from "../covers.js";
import { el } from "../dom.js";
import { dayText, formatDuration, formatHours, formatTime, startOfTodayMs, upcomingText } from "../format.js";
import { icon } from "../icons.js";
import { navigate } from "../navigate.js";
import { mountView } from "../view.js";
import { calendarActivity, dailyActivity, dateKey, groupedActivity, heatLevel, mergeIntervals, spansBetween } from "./activity-data.js";
import { activityEntries, activityList } from "./activity-list.js";
import { episodeLabel, serviceName } from "./media.js";
import { coversQuestion } from "./online-artwork.js";

const SHOWS = 9;
const NEXT = 6;
const DAY_MS = 86_400_000;
// The colours of Home and Reports: one per kind of activity.
const TYPES = [["video", "Shows and movies"], ["games", "Games"], ["music", "Music"], ["apps", "Apps and sites"], ["other", "Everything else"]];
const KINDS = {
  movie: "video", tv_show: "video", tv_episode: "video", video: "video", game: "games",
  artist: "music", music_album: "music", music_track: "music", application: "apps", website: "apps",
};
const typeOf = (span) => KINDS[span.effective_subject_kind] || "other";
const HEAT_HOURS = [0, 6, 12, 18];
const hourRange = (hour) => String(hour).padStart(2, "0") + "–" + String(hour + 6).padStart(2, "0");
const shortDay = new Intl.DateTimeFormat(undefined, { weekday: "short" });

const total = (intervals) => intervals.reduce((sum, [start, end]) => sum + end - start, 0);
const count = (n, one, many = one + "s") => `${n.toLocaleString()} ${n === 1 ? one : many}`;

function heading(iconName, title, open) {
  return el("div", { class: "home-heading" }, icon(iconName), el("h2", {}, title),
    open ? el("button", { type: "button", class: "icon-button", "aria-label": `Open ${title}`, onclick: open }, icon("right")) : null);
}

/** Playing time per kind of activity between two moments; overlaps count once per kind. */
function byType(groups, from, to) {
  const lanes = new Map(TYPES.map(([type]) => [type, []]));
  for (const { span, intervals } of groups) {
    for (const [start, end] of intervals) {
      if (end > from && start < to) lanes.get(typeOf(span)).push([Math.max(start, from), Math.min(end, to)]);
    }
  }
  for (const [type, intervals] of lanes) lanes.set(type, mergeIntervals(intervals));
  return lanes;
}

function todaySection(groups, today) {
  const from = startOfTodayMs();
  const to = startOfTodayMs(1);
  const lanes = byType(groups, from, to);
  const used = TYPES.filter(([type]) => lanes.get(type).length);
  const overlaps = used.reduce((sum, [type]) => sum + total(lanes.get(type)), 0) > today + 60_000;
  return el("section", {}, heading("clock", "Today", () => navigate("calendar")),
    el("strong", { class: "big-number" }, formatHours(today)),
    el("div", { class: "timeline", "aria-hidden": "true" }, (used.length ? used : [["other"]]).map(([type]) =>
      el("div", { class: "timeline-lane" }, lanes.get(type).map(([start, end]) => el("i", { class: `fill-${type}`,
        style: `left:${(start - from) / (to - from) * 100}%;width:${(end - start) / (to - from) * 100}%` }))))),
    el("div", { class: "axis", "aria-hidden": "true" }, ["00", "06", "12", "18", "24"].map((hour) => el("span", {}, hour))),
    used.length
      ? el("dl", { class: "legend" }, used.flatMap(([type, label]) => [el("dt", {}, el("i", { class: `swatch fill-${type}` }), label), el("dd", {}, formatHours(total(lanes.get(type))))]))
      : el("p", { class: "muted" }, "Nothing recorded yet today."),
    overlaps ? el("p", { class: "muted overlap-note" }, "Things done at the same time count for each kind, but once in the total.") : null);
}

function weekSection(groups, days, weekDate) {
  const weeks = Array.from({ length: 7 }, (_, i) => {
    const date = weekDate(i);
    const lanes = byType(groups, +date, +new Date(date.getFullYear(), date.getMonth(), date.getDate() + 1));
    return { date, parts: TYPES.map(([type]) => [type, total(lanes.get(type))]).filter(([, ms]) => ms > 0) };
  });
  const max = Math.max(1, ...days.values());
  const all = [...days.values()].reduce((sum, ms) => sum + ms, 0);
  return el("section", {}, heading("reports", "Last 7 days", () => navigate("reports")),
    el("div", { class: "week-stack" }, weeks.map(({ date, parts }, i) => {
      const day = days.get(dateKey(date)) || 0;
      const label = `${date.toLocaleDateString()}: ${formatHours(day)}`;
      // As high as the day's total; things done at the same time share it.
      const sum = parts.reduce((all, [, ms]) => all + ms, 0);
      return el("div", { class: i === 6 ? "is-today" : "", role: "img", "aria-label": label, title: label },
        el("span", { class: "week-stack-bar" }, parts.map(([type, ms]) => el("i", { class: `fill-${type}`, style: `height:${ms / sum * day / max * 100}%` }))),
        el("small", {}, shortDay.format(date)));
    })),
    el("p", { class: "muted" }, el("strong", {}, formatHours(all)), ` on ${count(days.size, "active day")}`));
}

function heatSection(groups, weekDate) {
  const intervals = mergeIntervals(groups.flatMap((group) => group.intervals));
  const columns = [el("div", { class: "week-heat-day" }, el("small", {}, "\u00a0"), HEAT_HOURS.map((hour) => el("small", { class: "week-heat-cell" }, hourRange(hour))))];
  for (let i = 0; i < 7; i++) {
    const date = weekDate(i);
    const at = (hour) => +new Date(date.getFullYear(), date.getMonth(), date.getDate(), hour);
    columns.push(el("div", { class: "week-heat-day" }, el("small", {}, shortDay.format(date)), HEAT_HOURS.map((hour) => {
      const ms = intervals.reduce((sum, [start, end]) => sum + Math.max(0, Math.min(end, at(hour + 6)) - Math.max(start, at(hour))), 0);
      const label = `${date.toLocaleDateString()}, ${hourRange(hour)}, ${formatDuration(ms)}`;
      return el("span", { class: `week-heat-cell heatmap-cell heat-${heatLevel(ms)}`, title: label, role: "img", "aria-label": label });
    })));
  }
  return el("section", {}, heading("calendar", "When you are active"), el("div", { class: "week-heat" }, columns));
}

/** The last shows (or movies) watched: a large one, and a strip to pick another. */
function watchSection(rows, behind) {
  const movies = rows[0].media_type === "movie";
  const hero = el("div", { class: "hero" });
  let chosen = null;

  function choose(row, button) {
    if (chosen) chosen.setAttribute("aria-pressed", "false");
    chosen = button;
    button.setAttribute("aria-pressed", "true");
    const item = { kind: row.subject_kind, name: row.name, id: row.subject_id };
    const picture = cover(item, { title: true });
    behind.replaceChildren(backdropOf(item, picture));
    const last = el("p", { class: "hero-episode" });
    const seen = el("p", { class: "muted" }, row.playing_now ? "Playing now" : row.last_played_utc_ms === null ? "" : `Last watched ${row.total_ms ? when(row.last_played_utc_ms) : onDay(row.last_played_utc_ms)}`);
    const open = () => navigate("title", { row, from: "overview" });
    hero.replaceChildren(
      el("button", { type: "button", class: "cover-button", "aria-label": `Open ${row.name}`, onclick: open }, picture),
      el("div", { class: "hero-text" }, el("h3", { dir: "auto" }, row.name), last,
        row.total_ms ? el("p", { class: "hero-facts" }, movies ? count(row.session_count, "session") : count(row.item_count, "episode"), ", ", formatHours(row.total_ms), " watched") : null,
        seen,
        el("div", { class: "toolbar" }, el("button", { type: "button", class: "primary", onclick: open }, movies ? "Open the movie" : "Open the show"))));
    if (row.last_played_utc_ms === null) return;
    // The newest session says which episode it was, and where it played.
    api.mediaSessions({ subject_id: row.subject_id, service: null, from_ms: Math.max(0, row.last_played_utc_ms - 7 * DAY_MS), to_ms: row.last_played_utc_ms + 1, limit: 1, offset: 0 })
      .then(({ items: [session] }) => {
        if (chosen !== button || !session) return;
        if (!movies) last.append(episodeText(session));
        if (!row.playing_now) seen.append(` in ${session.service === "windows" ? session.media_app || "a player" : serviceName(session.service)}`);
      }).catch(() => {});
  }

  const buttons = rows.map((row) => {
    const button = el("button", { type: "button", "aria-pressed": "false", "aria-label": row.name, title: row.name, onclick: () => choose(row, button) },
      cover({ kind: row.subject_kind, name: row.name, id: row.subject_id }, { title: true }));
    return button;
  });
  choose(rows[0], buttons[0]);
  return el("section", {}, heading("video", movies ? "Watched last" : "Continue watching", () => navigate("video")), hero, el("div", { class: "strip" }, buttons));
}

const onDay = (ms) => {
  const day = dayText(ms);
  return /^(Today|Yesterday)$/.test(day) ? day.toLowerCase() : "on " + day;
};
const when = (ms) => `${onDay(ms)} at ${formatTime(ms).slice(11, 16)}`;

function episodeText(session) {
  const place = [session.season ? `Season ${session.season}` : "", session.episode ? `episode ${session.episode}` : ""].filter(Boolean).join(", ");
  let name = session.item_name || "";
  if (name.toLowerCase().startsWith(session.group_name.toLowerCase())) name = name.slice(session.group_name.length);
  name = name.replace(/^[\s:–-]+/, "").replace(/^(S\d+\s*)?E\d+(\s*[-–]\s*E?\d+)?[\s:–-]*/i, "");
  return [place.charAt(0).toUpperCase() + place.slice(1) || episodeLabel(session), name ? `“${name}”` : ""].filter(Boolean).join(" ");
}

/** The next episode of up to six shows from the user's Stremio calendar; null (no section at all) when there are none. */
function nextSection(items) {
  const seen = new Set();
  const entries = [];
  for (const item of items) {
    const key = item.show_subject_id ?? item.imdb_id;
    if (seen.has(key)) continue;
    seen.add(key);
    entries.push(item);
    if (entries.length === NEXT) break;
  }
  if (!entries.length) return null;
  const open = (item) => navigate("title", { from: "overview", row: {
    subject_id: item.show_subject_id, subject_kind: "tv_show", media_type: "show", name: item.show_name, group_subject_id: null, group_name: null,
    total_ms: 0, session_count: 0, play_count: 0, view_count: 0, item_count: 0, first_played_utc_ms: null, last_played_utc_ms: null,
    playing_now: false, services: [], merged_count: 0 } });
  return el("section", { class: "next-episodes" }, heading("calendar", "Next episodes"),
    el("ul", { class: "next-list" }, entries.map((item) => {
      const inside = [cover({ kind: "tv_show", name: item.show_name, id: item.show_subject_id }, { title: false }),
        el("span", { class: "next-text" }, el("small", { class: "next-day" }, upcomingText(item.released_utc_ms)), el("strong", { dir: "auto" }, item.show_name),
          el("small", { class: "muted" }, `Season ${item.season}, episode ${item.episode}`))];
      return el("li", {}, item.show_subject_id === null || item.show_subject_id === undefined
        ? el("div", { class: "next-entry" }, inside)
        : el("button", { type: "button", class: "next-entry", onclick: () => open(item) }, inside));
    })),
    el("p", { class: "muted next-source" }, "From your Stremio calendar"));
}

function smallList(items, empty) {
  if (!items.length) return el("p", { class: "muted" }, empty);
  return el("ul", { class: "small-list" }, items.map(({ item, name, note, value }) => el("li", {}, cover(item, { shape: "square" }),
    el("span", {}, el("strong", { dir: "auto" }, name), note ? el("small", { class: "muted", dir: "auto" }, note) : null), el("span", { class: "muted" }, value))));
}

function gamesSection(rows) {
  const games = new Map();
  for (const row of rows) {
    const game = games.get(row.subject_id) || { id: row.subject_id, name: row.name, ms: 0 };
    game.ms += row.total_ms;
    games.set(row.subject_id, game);
  }
  const top = [...games.values()].sort((a, b) => b.ms - a.ms).slice(0, 3);
  return el("section", {}, heading("games", "Games, last 30 days", () => navigate("games")),
    top.length ? el("div", { class: "trio" }, top.map((game) => el("button", { type: "button", class: "card", onclick: () => navigate("games", game) },
      cover({ kind: "game", name: game.name, id: game.id }, { title: true }), el("strong", { dir: "auto" }, game.name), el("small", { class: "muted" }, formatHours(game.ms)))))
      : el("p", { class: "muted" }, "No games in the last 30 days."));
}

function musicSection(groups) {
  const songs = groups.filter(({ span }) => span.effective_subject_kind === "music_track")
    .sort((a, b) => b.plays - a.plays || b.duration - a.duration).slice(0, 4);
  return withCredit(el("section", {}, heading("music", "On repeat this week", () => navigate("music")),
    smallList(songs.map(({ span, plays }) => {
      const artist = span.track_artist || "";
      const name = span.effective_subject_name || "";
      const prefix = artist + " - ";
      return { item: coverOf(span), name: artist && name.startsWith(prefix) ? name.slice(prefix.length) : name, note: artist, value: count(plays, "play") };
    }), "No music this week.")));
}

function appsSection(groups) {
  const apps = groups.filter(({ span }) => typeOf(span) === "apps").sort((a, b) => b.duration - a.duration).slice(0, 4);
  return el("section", {}, heading("apps", "Apps and sites this week", () => navigate("reports")),
    smallList(apps.map(({ span, duration }) => ({ item: coverOf(span), name: span.effective_subject_name.replace(/\.exe$/i, ""), value: formatHours(duration) })), "No apps or sites this week."));
}

export function overview(container) {
  const title = new Date().toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long" });
  mountView(container, { title, async load(out) {
    const now = new Date();
    const weekDate = (offset) => new Date(now.getFullYear(), now.getMonth(), now.getDate() - 6 + offset);
    const weekStart = +weekDate(0);
    const media = (type) => api.listMedia({ media_types: [type], level: "group", sort: "last_played", limit: SHOWS, offset: 0 }).then((page) => page.items).catch(() => []);
    const [week, shows, movies, played, next] = await Promise.all([
      spansBetween(weekStart, +now),
      media("show"),
      media("movie"),
      api.gamesDaily({ from_ms: startOfTodayMs(-29), to_ms: startOfTodayMs(1), subject_id: null }).then((daily) => daily.rows).catch(() => []),
      // Only what the user's own Stremio calendar holds; a failure is just no section.
      api.nextEpisodes({ from_ms: startOfTodayMs(), to_ms: startOfTodayMs() + 399 * DAY_MS, first_per_show: true, limit: 500 }).then((answer) => answer.items).catch(() => []),
    ]);
    const spans = calendarActivity(week).filter((span) => span.kind !== "app_running");
    const days = dailyActivity(spans, weekStart, +now);
    const groups = groupedActivity(spans, weekStart, +now);
    const recent = activityEntries(spans, weekStart, +now).slice(0, 6);
    const behind = el("div", { class: "behind" });
    // A movie of an imported watchlist was not watched yet.
    const watched = shows.length ? shows : movies.filter((row) => row.last_played_utc_ms !== null);
    out.append(behind, el("div", { class: "home" },
      el("div", { class: "home-main" },
        coversQuestion(() => navigate("overview")),
        watched.length ? watchSection(watched, behind) : el("section", {}, heading("video", "Continue watching", () => navigate("video")),
          el("p", { class: "muted" }, "The shows and movies you watch appear here, with the episode you were at.")),
        nextSection(next),
        el("div", { class: "pair" }, gamesSection(played), musicSection(groups)),
        el("div", { class: "pair" }, appsSection(groups),
          el("section", {}, heading("history", "Recent activity", () => navigate("history")), activityList(recent, "Your recent activity will appear here.")))),
      el("aside", { class: "side-panel", "aria-label": "Your week" }, todaySection(groups, days.get(dateKey(now)) || 0), weekSection(groups, days, weekDate), heatSection(groups, weekDate))));
  } });
}
