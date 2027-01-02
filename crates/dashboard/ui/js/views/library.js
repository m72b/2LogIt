// The libraries (Shows and movies, Music) as walls of covers, and the page of
// one show, movie, artist, song, ...
import { api, describeError } from "../api.js";
import { backdropOf, cover, withCredit } from "../covers.js";
import { badge, el, emptyState, labeled, select } from "../dom.js";
import { dayText, formatHours, startOfTodayMs, upcomingText } from "../format.js";
import { icon } from "../icons.js";
import { markControl, smallStars, statusFilter } from "../marks.js";
import { markNav, navigate } from "../navigate.js";
import { mountView } from "../view.js";
import { MAX_DAYS, serviceName, sessionsList } from "./media.js";
import { mergeSection } from "./merge.js";

const PAGE = 48;
const SESSION_PAGE = 500; // the engine's largest page
const MAX_SESSIONS = 10_000;
const DAY_MS = 86_400_000;
const LIBRARIES = {
  video: { title: "Shows and movies", tabs: [["show", "Shows"], ["movie", "Movies"], ["video", "Videos"], ["podcast", "Podcasts"], ["audiobook", "Audiobooks"]],
    empty: "Shows, movies and videos appear here once a player on this PC, Stremio, Jellyfin, Plex or Trakt has reported them. Set those up under Settings." },
  music: { title: "Music", tabs: [["artist", "Artists"], ["song", "Songs"]],
    empty: "Artists and songs appear here once you play music on this PC, or connect Spotify or Last.fm under Settings." },
};
const state = {
  video: { tab: "show", sort: "last_played", search: "", status: null },
  music: { tab: "artist", sort: "time", search: "" },
};
const GROUPS = new Set(["tv_show", "artist", "music_album", "podcast"]);
const ITEMS = { show: "episode", podcast: "episode", music: "song", audiobook: "chapter" };
let notice = null; // shown once, after a merge

const count = (n, one) => `${n.toLocaleString()} ${n === 1 ? one : one + "s"}`;
const MARKED = new Set(["show", "movie"]); // the tabs whose entries can have a status and a rating
const shapeOf = (row) => (["movie", "show"].includes(row.media_type) ? "poster" : "square");
const itemOf = (row) => ({ kind: row.subject_kind, name: row.name, id: row.subject_id, artist: row.media_type === "music" ? row.group_name : null });

/** "Artist - Song" -> "Song" where the artist is shown anyway. */
function songName(row) {
  const prefix = (row.group_name || "") + " - ";
  return row.group_name && row.name.startsWith(prefix) ? row.name.slice(prefix.length) : row.name;
}

function facts(row) {
  const time = row.total_ms > 0 ? formatHours(row.total_ms) : "";
  const views = row.view_count ? count(row.view_count, "view") : "";
  if (row.subject_kind === "music_track") return [row.group_name, count(row.play_count, "play")].filter(Boolean).join(", ");
  if (GROUPS.has(row.subject_kind)) return [row.item_count ? count(row.item_count, ITEMS[row.media_type] || "item") : "", time].filter(Boolean).join(", ");
  return [time, views].filter(Boolean).join(", ");
}

function card(row, from) {
  return el("button", { type: "button", class: "card", onclick: () => navigate("title", { row, from }) },
    cover(itemOf(row), { shape: shapeOf(row), title: true }),
    el("strong", { dir: "auto", title: row.name }, row.subject_kind === "music_track" ? songName(row) : row.name),
    el("small", { class: "muted", dir: "auto" }, row.playing_now ? "Playing now" : facts(row)),
    smallStars(row.rating));
}

/** Rows of list_media, page by page, drawn by `draw(rows)` with "Load more". */
function pages(query, draw, empty) {
  const holder = el("div", {}, el("p", { class: "muted" }, "Loading…"));
  const shown = new Set();
  const failed = el("p", { class: "notice err", role: "alert", hidden: true });
  const more = el("button", { type: "button", onclick: () => load() });
  const pager = el("div", { class: "pager" }, more);
  const listIn = (node) => (node.matches(".wall, .small-list") ? node : node.querySelector(".wall, .small-list"));
  let offset = 0;
  let list = null;
  async function load() {
    more.disabled = true;
    failed.hidden = true;
    try {
      const page = await api.listMedia({ limit: PAGE, offset, ...query });
      offset += page.items.length;
      // While something plays, a row can move to the next page.
      const rows = page.items.filter((row) => !shown.has(row.subject_id));
      for (const row of rows) shown.add(row.subject_id);
      if (list && rows.length) {
        const added = [...listIn(draw(rows)).children];
        const focused = document.activeElement === more || document.activeElement === document.body;
        list.append(...added);
        if (focused) (added[0].matches("button") ? added[0] : added[0].querySelector("button"))?.focus({ preventScroll: true });
      } else if (!list) {
        const content = rows.length ? draw(rows) : empty();
        list = rows.length ? listIn(content) : null;
        holder.replaceChildren(content, failed, pager);
      }
      more.textContent = `Load more (${Math.max(0, page.total - offset).toLocaleString()} left)`;
      pager.hidden = !page.items.length || offset >= page.total;
    } catch (err) {
      const d = describeError(err);
      failed.textContent = `${d.title}: ${d.text}`;
      failed.hidden = false;
      more.textContent = "Try again";
      if (!list) holder.replaceChildren(failed, pager);
    } finally {
      more.disabled = false;
    }
  }
  load();
  return holder;
}

export function library(container, kind) {
  const { title, tabs, empty } = LIBRARIES[kind];
  const filter = state[kind];
  const search = el("input", { type: "search", placeholder: "Search", "aria-label": `Search ${title.toLowerCase()}`, value: filter.search, maxLength: 100 });
  const sort = select([["last_played", "Last played"], ["time", "Most time"], ["plays", "Most plays"], ["name", "Name"]], filter.sort);
  const buttons = tabs.map(([id, label]) => el("button", { type: "button", "aria-pressed": String(filter.tab === id), onclick: () => {
    filter.tab = id;
    buttons.forEach((button, i) => button.setAttribute("aria-pressed", String(tabs[i][0] === id)));
    fill();
  } }, label));
  const wall = el("div", {});
  const marked = () => kind === "video" && MARKED.has(filter.tab);
  const status = statusFilter("tv_show", filter.status, (value) => {
    filter.status = value;
    fill();
  });
  const statusField = labeled("Status", status);
  const toLetterboxd = el("button", { type: "button", onclick: () => navigate("letterboxd") }, "Letterboxd");

  function fill() {
    statusField.hidden = !marked();
    toLetterboxd.hidden = kind !== "video" || filter.tab !== "movie";
    const song = filter.tab === "song";
    const query = {
      media_types: [kind === "music" ? "music" : filter.tab],
      level: song ? "item" : "group",
      search: filter.search || null,
      sort: filter.sort,
      status: marked() ? filter.status : null,
    };
    wall.replaceChildren(pages(query,
      (rows) => withCredit(el("div", {}, el("div", { class: `wall ${shapeOf(rows[0]) === "square" ? "is-square" : ""}` }, rows.map((row) => card(row, kind)))), true),
      () => (filter.search ? emptyState("Nothing matches", "Try another name.") : emptyState("Nothing here yet", empty))));
  }
  let typing;
  search.addEventListener("input", () => {
    clearTimeout(typing);
    typing = setTimeout(() => {
      if (!wall.isConnected || filter.search === search.value.trim()) return;
      filter.search = search.value.trim();
      fill();
    }, 300);
  });
  sort.addEventListener("change", () => {
    filter.sort = sort.value;
    fill();
  });

  mountView(container, { title, async load(out) {
    await api.status(); // says so when the engine is not running
    if (notice) {
      out.append(el("p", { class: "notice ok", role: "status" }, notice));
      notice = null;
    }
    out.append(el("div", { class: "wall-tools" }, el("div", { class: "tabs", role: "group", "aria-label": "Show" }, buttons), el("div", { class: "toolbar" }, toLetterboxd, search, kind === "video" ? statusField : null, labeled("Sort", sort))), wall);
    fill();
  } });
}

/** The row again, with today's figures; null when it was merged or removed meanwhile. */
async function fresh(row) {
  const page = await api.listMedia({ media_types: [row.media_type], level: GROUPS.has(row.subject_kind) || row.group_subject_id === null ? "group" : "item",
    search: Array.from(row.name).slice(0, 100).join(""), limit: SESSION_PAGE, offset: 0 });
  return page.items.find((item) => item.subject_id === row.subject_id) || (page.total > page.items.length ? row : null);
}

/** Every session of a show, newest first (the engine reads at most 400 days at a time). */
async function allSessions(row) {
  const sessions = [];
  const seen = new Set();
  const first = row.first_played_utc_ms ?? row.last_played_utc_ms;
  let to = Math.max(Date.now(), row.last_played_utc_ms) + 1;
  while (to > first && sessions.length < MAX_SESSIONS) {
    const from = Math.max(0, first, to - MAX_DAYS * DAY_MS);
    let offset = 0;
    let total = 1;
    while (offset < total && sessions.length < MAX_SESSIONS) {
      const page = await api.mediaSessions({ subject_id: row.subject_id, service: null, from_ms: from, to_ms: to, limit: SESSION_PAGE, offset });
      if (!page.items.length) break;
      // A session that crosses into the next window is in both.
      for (const session of page.items) if (!seen.has(session.span_id)) { seen.add(session.span_id); sessions.push(session); }
      offset += page.items.length;
      total = page.total;
    }
    if (from <= first) break;
    to = from;
  }
  return sessions;
}

/** Time played, without the breaks inside a session; sessions at the same time (the same episode under two names) count once. */
function playedIn(sessions) {
  let total = 0;
  let end = -Infinity;
  let items = new Map();
  const close = () => { total += Math.max(0, ...items.values()); };
  for (const s of [...sessions].sort((a, b) => a.start_utc_ms - b.start_utc_ms)) {
    if (s.start_utc_ms >= end) {
      close();
      items = new Map();
    }
    items.set(s.item_subject_id, (items.get(s.item_subject_id) || 0) + s.duration_ms);
    end = Math.max(end, s.end_utc_ms ?? Date.now());
  }
  close();
  return total;
}

function episodeName(session) {
  let name = session.item_name || "";
  if (name.toLowerCase().startsWith(session.group_name.toLowerCase())) name = name.slice(session.group_name.length);
  return name.replace(/^[\s:–-]+/, "").replace(/^(S\d+\s*)?E\d+(\s*[-–]\s*E?\d+)?[\s:–-]*/i, "");
}

/** Episodes an imported list says were watched, as sessions without a time; those played here too are left out. */
function importedSessions({ episodes }, sessions) {
  const here = new Set(sessions.map((s) => `${s.season ?? null}x${s.episode}`));
  return episodes.filter((e) => !here.has(`${e.season}x${e.episode}`))
    .map((e) => ({ season: e.season, episode: e.episode, start_utc_ms: e.watched_utc_ms, imported: true, item_name: "", group_name: "", service: "tvtime", duration_ms: 0 }));
}

/** A show's episodes by season, with the time each was really played. */
function seasons(sessions) {
  const all = new Map();
  for (const session of sessions) {
    const season = session.season ?? null;
    if (!all.has(season)) all.set(season, new Map());
    const key = session.episode ?? `item ${session.item_subject_id}`;
    const episodes = all.get(season);
    if (!episodes.has(key)) episodes.set(key, []);
    episodes.get(key).push(session);
  }
  const order = [...all.keys()].sort((a, b) => (b ?? -1) - (a ?? -1));
  const list = el("ol", { class: "episodes" });
  const buttons = order.map((season) => el("button", { type: "button", onclick: () => pick(season) },
    el("strong", {}, season === null ? "Other" : season === 0 ? "Specials" : `Season ${season}`), el("small", { class: "muted" }, count(all.get(season).size, "episode"))));
  function pick(season) {
    buttons.forEach((button, i) => button.setAttribute("aria-pressed", String(order[i] === season)));
    const episodes = [...all.get(season)].sort(([a], [b]) => (typeof a === "number" ? a : 1e9) - (typeof b === "number" ? b : 1e9));
    list.replaceChildren(...episodes.map(([, plays]) => {
      const newest = plays[0];
      const number = newest.episode ? newest.episode_end && newest.episode_end !== newest.episode ? `${newest.episode}–${newest.episode_end}` : String(newest.episode) : "";
      const where = [...new Set(plays.map((s) => (s.service === "windows" ? s.media_app || "this PC" : serviceName(s.service))))].join(", ");
      return el("li", {}, el("span", { class: "muted" }, number),
        el("span", {}, el("strong", { dir: "auto" }, episodeName(newest) || (number ? `Episode ${number}` : newest.item_name)),
          el("small", { class: "muted" }, newest.start_utc_ms === null ? `Watched, ${where}` : `${dayText(newest.start_utc_ms)}, ${where}`)),
        el("span", { class: "muted" }, newest.imported ? "" : `${plays.some((s) => s.confidence === "estimated") ? "about " : ""}${formatHours(playedIn(plays))}`));
    }));
  }
  if (order.length) pick(order[0]);
  return el("section", {}, el("div", { class: "seasons", role: "group", "aria-label": "Seasons" }, buttons), list);
}

/** The next episode of a show in the user's Stremio calendar; null when there is none or it cannot be read. */
async function nextEpisode(subjectId) {
  try {
    const { items } = await api.nextEpisodes({ from_ms: startOfTodayMs(), to_ms: startOfTodayMs() + 399 * DAY_MS, first_per_show: true, limit: 500 });
    return items.find((item) => item.show_subject_id === subjectId) || null;
  } catch {
    return null;
  }
}

/** One show, movie, artist, song, podcast or video: {row, from}. */
export function titlePage(container, target) {
  if (!target) {
    navigate("video");
    return;
  }
  const section = target.row.media_type === "music" ? "music" : "video";
  markNav(section);
  const from = target.from || section;
  const backText = { overview: "Home", music: "Music", video: "Shows and movies", title: target.parent?.row.name }[from];
  const back = el("button", { type: "button", class: "back-button", onclick: () => (from === "title" ? navigate("title", target.parent) : navigate(from)) }, icon("left"), backText);

  mountView(container, { title: target.row.subject_kind === "music_track" ? songName(target.row) : target.row.name, back, async load(out) {
    const row = await fresh(target.row);
    if (!row) {
      out.append(emptyState("No longer here", `${target.row.name} was merged with another entry, hidden or removed.`));
      container.classList.remove("is-title");
      return;
    }
    const isShow = row.subject_kind === "tv_show";
    // Lists from other sites add to the page; without them it still opens.
    const lists = isShow || row.subject_kind === "movie" ? await api.importedTitle(row.subject_id).catch(() => null) : null;
    const sessions = isShow && row.last_played_utc_ms !== null && row.total_ms > 0 ? await allSessions(row) : [];
    const imported = isShow && lists ? importedSessions(lists, sessions) : [];
    const next = isShow ? await nextEpisode(row.subject_id) : null;
    const picture = cover(itemOf(row), { shape: shapeOf(row), title: true });
    const backdrop = backdropOf(itemOf(row), picture);
    const kindName = { show: "Series", movie: "Movie", video: "Video", music: row.subject_kind === "artist" ? "Artist" : "Song", podcast: "Podcast", audiobook: "Audiobook" }[row.media_type];
    const head = withCredit(el("section", { class: "title-hero" }, picture, el("div", {},
      el("span", { class: "badges" }, badge(kindName, "info"), row.playing_now ? badge("Playing now", "ok") : null),
      el("p", { class: "title-name", dir: "auto", "aria-hidden": "true" }, row.subject_kind === "music_track" ? songName(row) : row.name),
      el("p", { class: "muted" }, facts(row)),
      isShow || row.subject_kind === "movie" ? markControl({ kind: row.subject_kind, mark: row, save: (status, rating) => api.setMark(row.subject_id, status, rating) }) : null)));
    const pair = (label, value) => (value ? [el("dt", {}, label), el("dd", {}, value)] : []);
    const about = el("aside", { class: "panel-card" }, el("h2", {}, "Your time"), el("dl", { class: "fact-list" },
      pair("Played", row.total_ms > 0 ? formatHours(row.total_ms) : ""), pair("Plays", row.play_count ? row.play_count.toLocaleString() : ""), pair("Views", row.view_count ? row.view_count.toLocaleString() : ""),
      pair("First", row.first_played_utc_ms === null ? "" : dayText(row.first_played_utc_ms)), pair("Last", row.last_played_utc_ms === null ? "" : dayText(row.last_played_utc_ms)),
      pair("From", (row.services || []).map(serviceName).join(", ")), (lists?.progress || []).flatMap((p) => pair(serviceName(p.source), p.total ? `${p.watched} of ${p.total} episodes` : `${p.watched} ${p.watched === 1 ? "episode" : "episodes"}`)), pair("Next", next ? upcomingText(next.released_utc_ms) : "")));

    const body = el("div", { class: "title-body" });
    if (isShow && (sessions.length || imported.length)) body.append(seasons([...sessions, ...imported]), sessions.length >= MAX_SESSIONS ? el("p", { class: "muted" }, `Only the newest ${MAX_SESSIONS.toLocaleString()} sessions are listed.`) : "");
    else if (isShow && lists?.progress.length) body.append(el("p", { class: "muted" }, "Imported from a list that does not name the episodes."));
    else if (GROUPS.has(row.subject_kind)) {
      body.append(withCredit(el("section", {}, el("h2", {}, row.media_type === "music" ? "Songs" : "Episodes"),
        pages({ group_subject_id: row.subject_id, media_types: [], sort: "plays", search: null }, (items) => el("ul", { class: "small-list" }, items.map((item) => el("li", {}, cover(itemOf(item), { shape: "square" }),
          el("button", { type: "button", class: "link-button", onclick: () => navigate("title", { row: item, from: "title", parent: target }) }, el("strong", { dir: "auto" }, songName(item)),
            el("small", { class: "muted" }, item.last_played_utc_ms === null ? "" : dayText(item.last_played_utc_ms))),
          el("span", { class: "muted" }, `${item.play_count ? count(item.play_count, "play") : count(item.view_count, "view")}${item.total_ms > 0 ? ", " + formatHours(item.total_ms) : ""}`)))), () => el("p", { class: "muted" }, "Nothing played.")))));
    }
    const more = el("div", { class: "title-more" });
    if (row.last_played_utc_ms !== null && row.total_ms > 0) {
      const to = Math.max(row.last_played_utc_ms, Date.now()) + 1;
      const since = Math.max(0, row.last_played_utc_ms - (MAX_DAYS - 1) * DAY_MS);
      const load = () => el("div", {}, sessionsList({ subject_id: row.subject_id, service: null, from_ms: since, to_ms: Math.min(to, row.last_played_utc_ms + DAY_MS) }, "No sessions with a watch time.", true, GROUPS.has(row.subject_kind)),
        row.first_played_utc_ms < since ? el("p", { class: "muted" }, `Sessions before ${dayText(since)} are counted, but not listed here. History has them.`) : null);
      if (GROUPS.has(row.subject_kind)) {
        const details = el("details", { class: "howto" }, el("summary", {}, "Sessions"));
        details.addEventListener("toggle", () => details.open && details.childElementCount === 1 && details.append(load()));
        more.append(details);
      } else body.append(el("section", {}, el("h2", {}, "Sessions"), load()));
    } else if (!GROUPS.has(row.subject_kind)) body.append(el("p", { class: "muted" }, !row.total_ms && ["letterboxd", "imdb", "tvtime", "myanimelist"].some((s) => row.services?.includes(s)) ? `Imported from ${row.services.map(serviceName).join(" and ")}, without a watch time.` : "Views only: there are no sessions with a watch time."));
    more.append(el("details", { class: "howto" }, el("summary", {}, "Merge with another entry"),
      mergeSection({ id: row.subject_id, kind: row.subject_kind, display_name: row.name, merged_count: row.merged_count }, { onChanged: (message) => {
        notice = message;
        navigate(section);
      } })));
    body.append(more);
    out.append(backdrop, head, el("div", { class: "title-columns" }, body, about));
  } });
  container.classList.add("is-title");
}
