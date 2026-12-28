import { api, describeError } from "../api.js";
import { badge, el, labeled, select, table } from "../dom.js";
import { dateInputToMs, formatDuration, formatTime, startOfTodayMs } from "../format.js";
import { mountView } from "../view.js";
import { mergeSection } from "./merge.js";
import { lastfmCredit } from "./music-services.js";

const MAX_DAYS = 400; // the engine's limit for one media_daily request
const DAY_MS = 86400000;
const SESSION_PAGE = 100;
const LIBRARY_PAGE = 50;
const STATUS_REFRESH_MS = 5000;
const state = { type: "", source: "", range: "7d", from: "", to: "" };
// The library keeps its own filters: it is all time, whatever the days above.
const library = { type: "", search: "", sort: "time" };
// Groups whose rows open their items (episodes, tracks) instead of sessions.
const GROUP_KINDS = new Set(["tv_show", "artist", "music_album", "podcast"]);

const TYPE_NAMES = { show: "Show", movie: "Movie", video: "Video", music: "Music", podcast: "Podcast", audiobook: "Audiobook" };
const ITEM_NAMES = {
  show: ["episode", "episodes"],
  music: ["track", "tracks"],
  podcast: ["episode", "episodes"],
  audiobook: ["chapter", "chapters"],
};
const DETECTION = {
  media_controls: "Windows media controls",
  command_line: "The file the player was opened with",
  player_web: "Player web interface",
  jellyfin: "Jellyfin",
  plex: "Plex",
  stremio: "Stremio",
  lastfm: "Last.fm",
};
// "spotify" covers both the live Spotify service and an imported Spotify history file.
const SERVICE_NAMES = { windows: "This PC", jellyfin: "Jellyfin", plex: "Plex", stremio: "Stremio", trakt: "Trakt", spotify: "Spotify", lastfm: "Last.fm", youtube: "YouTube" };
const serviceName = (s) => SERVICE_NAMES[s] || s;
/** "Plex · Living room TV" for a server-sourced session, else the app name. */
const sourceText = (service, device, app) => {
  if (service && service !== "windows") return [serviceName(service), device].filter(Boolean).join(" · ");
  return app || "";
};
const ESTIMATED_HELP =
  "Estimated: this player does not report when you pause, so the time counted runs until the player closes, except while you are away from the PC (and nothing is full screen).";
const IMPORT_ESTIMATES = {
  spotify: "Estimated from the track duration and the time Spotify reports for the play.",
  lastfm: "Estimated from the track duration or the time until the next scrobble.",
  trakt: "Estimated from the runtime and watch time reported by Trakt.",
};

const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;
const itemText = (type, n) => {
  const names = ITEM_NAMES[type];
  return names ? plural(n, names[0], names[1]) : "";
};

function resolveRange() {
  if (state.range === "today") return { from: startOfTodayMs(), to: startOfTodayMs(1) };
  if (state.range === "7d") return { from: startOfTodayMs(-6), to: startOfTodayMs(1) };
  if (state.range === "30d") return { from: startOfTodayMs(-29), to: startOfTodayMs(1) };
  const from = dateInputToMs(state.from);
  const to = dateInputToMs(state.to, 1); // the "to" date is inclusive
  if (from === null || to === null) throw { code: "bad_request", message: "Pick both a from and a to date." };
  if (to <= from) throw { code: "bad_request", message: "The to date must not be before the from date." };
  if (Math.round((to - from) / 86400000) > MAX_DAYS) {
    throw { code: "bad_request", message: `Pick at most ${MAX_DAYS} days at a time.` };
  }
  return { from, to };
}

/** "S2 E5", "S2 E5–E6", "E5" or "" for something that is not an episode. */
function episodeLabel(s) {
  if (s.episode === null || s.episode === undefined) return s.season ? `Season ${s.season}` : "";
  const e = s.episode_end && s.episode_end !== s.episode ? `E${s.episode}–E${s.episode_end}` : `E${s.episode}`;
  return s.season ? `S${s.season} ${e}` : e;
}

function clockTime(ms) {
  return formatTime(ms).slice(11, 19);
}

function sessionTitle(s) {
  const parts = [];
  if (s.media_type === "show") {
    const label = episodeLabel(s);
    if (label) parts.push(el("strong", {}, label));
    // The item name usually repeats the show and the S/E marker; show it only when it adds something.
    let rest = s.item_name || "";
    if (rest.toLowerCase().startsWith(s.group_name.toLowerCase())) rest = rest.slice(s.group_name.length);
    rest = rest.replace(/^[\s:\u2013-]+/, "");
    if (rest && !/^S\d+\s*E\d+/i.test(rest) && !/^E\d+/i.test(rest)) parts.push(" ", rest);
    else if (!episodeLabel(s)) parts.push(s.item_name);
  } else if (s.media_type === "music") {
    if (s.track_number) parts.push(el("span", { class: "muted" }, `#${s.track_number} `));
    parts.push(s.item_name);
    if (s.album) parts.push(" ", el("span", { class: "muted" }, `· ${s.album}`));
  } else if (s.media_type === "audiobook") {
    parts.push(s.item_name);
    if (s.chapter && s.chapter !== s.item_name) parts.push(" ", el("span", { class: "muted" }, `· ${s.chapter}`));
  } else {
    parts.push(s.item_name);
    if (s.year) parts.push(" ", el("span", { class: "muted" }, `(${s.year})`));
  }
  return el("span", {}, parts);
}

function sessionTimes(s) {
  const start = clockTime(s.start_utc_ms);
  if (s.end_utc_ms === null || s.end_utc_ms === undefined) return `${start} – now`;
  const sameDay = formatTime(s.start_utc_ms).slice(0, 10) === formatTime(s.end_utc_ms).slice(0, 10);
  return `${start} – ${sameDay ? "" : formatTime(s.end_utc_ms).slice(0, 10) + " "}${clockTime(s.end_utc_ms)}`;
}

function sessionBadges(s) {
  const out = [];
  if (s.open) out.push(badge("playing now", "ok"));
  if (s.confidence === "estimated") out.push(el("span", { title: IMPORT_ESTIMATES[s.service] || ESTIMATED_HELP, tabindex: 0 }, badge("estimated", "warn")));
  return out.length ? el("span", { class: "badges" }, out) : "";
}

const SESSION_COLUMNS = [
  { label: "What", render: sessionTitle },
  { label: "App", render: (s) => sourceText(s.service, s.device, s.media_app) },
  { label: "Time", class: "nowrap", render: sessionTimes },
  { label: "Duration", class: "num", render: (s) => formatDuration(s.duration_ms) },
  { label: "", render: sessionBadges },
];

/** Live "played so far" for a now-playing entry, from the last fetch. */
function playedMs(p) {
  if (p.playing && p.playing_since_utc_ms !== null && p.playing_since_utc_ms !== undefined) {
    return p.played_ms + Math.max(0, Date.now() - p.playing_since_utc_ms);
  }
  return p.played_ms;
}

/**
 * The "Now playing" card. It refreshes itself every few seconds and stops as
 * soon as it is no longer in the page (view switched or reloaded) or while
 * the window is hidden.
 */
function nowPlayingCard(first) {
  const body = el("div", {});
  const card = el("section", { class: "panel", "aria-label": "Now playing" }, el("h2", {}, "Now playing"), body);
  let status = first;
  let error = null;
  let busy = false;

  function paint() {
    if (error) {
      const d = describeError(error);
      body.replaceChildren(el("p", { class: "warn-text", role: "alert" }, `Could not read what is playing: ${d.title}: ${d.text}`));
      return;
    }
    if (!status.running) {
      body.replaceChildren(el("p", { class: "muted" }, "Media tracking is not running. Check Settings > Media."));
      return;
    }
    if (status.now_playing.length === 0) {
      body.replaceChildren(el("p", { class: "muted" }, "Nothing is playing right now."));
      return;
    }
    body.replaceChildren(
      ...(status.now_playing.some((p) => p.detection === "lastfm") ? [lastfmCredit()] : []),
      ...status.now_playing.map((p) =>
        el(
          "div",
          { class: "cand" },
          el(
            "div",
            { class: "cand-head" },
            el("span", { class: "exe" }, p.name),
            el("span", { class: "badges" }, [
              badge(TYPE_NAMES[p.media_type] || p.media_type, "info"),
              badge(p.playing ? "playing" : "paused", p.playing ? "ok" : ""),
              badge(
                p.counted ? "counted" : p.detection === "lastfm" ? "not counted until scrobbled" : "not counted yet (under 30 s)",
                p.counted ? "ok" : "warn",
              ),
            ]),
          ),
          el(
            "div",
            { class: "cand-facts" },
            el("span", {}, `Played so far ${formatDuration(playedMs(p))}`),
            p.app ? el("span", {}, p.app) : null,
            p.device ? el("span", {}, `Device: ${p.device}`) : null,
            el("span", {}, `Seen through ${DETECTION[p.detection] || p.detection}`),
          ),
        ),
      ),
    );
  }

  let ticks = 0;
  const perRefresh = Math.round(STATUS_REFRESH_MS / 1000);
  const timer = setInterval(async () => {
    if (!card.isConnected) {
      clearInterval(timer);
      return;
    }
    if (document.hidden) return;
    ticks += 1;
    if (ticks % perRefresh !== 0) {
      if (!error) paint(); // moves the "played so far" clock
      return;
    }
    if (busy) return;
    busy = true;
    try {
      status = await api.mediaStatus();
      error = null;
    } catch (err) {
      error = err;
    } finally {
      busy = false;
    }
    if (card.isConnected) paint();
  }, 1000);

  paint();
  return card;
}

/** "YouTube views": per day, views only (no watch times), never part of time totals. */
function viewsSection(views, error) {
  const head = el("div", { class: "section-head" }, el("h2", {}, "YouTube views"));
  if (error) {
    const d = describeError(error);
    return [head, el("p", { class: "warn-text", role: "alert" }, `Could not read the views: ${d.title}: ${d.text}`)];
  }
  if (views.rows.length === 0) {
    return [
      head,
      el("p", { class: "muted" }, "No YouTube views in this period. Import your YouTube history in Settings > Imports to see them here."),
    ];
  }
  const total = views.rows.reduce((sum, row) => sum + row.view_count, 0);
  head.append(el("span", { class: "muted" }, `${plural(total, "view", "views")} on ${plural(new Set(views.rows.map((v) => v.local_date)).size, "day", "days")}`));
  const columns = [
    { label: "Day", class: "nowrap", render: (row) => row.local_date },
    { label: "Name", render: (row) => row.name },
    { label: "Type", render: (row) => badge(TYPE_NAMES[row.media_type] || row.media_type, "info") },
    { label: "Channel", render: (row) => (row.channels || []).join(", ") },
    { label: "Views", class: "num", render: (row) => row.view_count },
  ];
  return [
    head,
    table(columns, views.rows),
    el(
      "p",
      { class: "muted" },
      "Views only: YouTube's file has no watch times, so these aren't counted in the time totals above.",
    ),
    views.truncated ? el("p", { class: "warn-text" }, "Only the newest rows are shown. Choose a shorter range.") : null,
  ].filter(Boolean);
}

export function media(container) {
  const type = select(
    [["", "All"], ["show", "Shows"], ["movie", "Movies"], ["video", "Videos"], ["music", "Music"], ["podcast", "Podcasts"], ["audiobook", "Audiobooks"]],
    state.type,
  );
  const source = select(
    [
      ["", "All"],
      ["windows", "This PC"],
      ["jellyfin", "Jellyfin"],
      ["plex", "Plex"],
      ["stremio", "Stremio"],
      ["trakt", "Trakt"],
      ["spotify", "Spotify (live and import)"],
      ["lastfm", "Last.fm"],
      ["youtube", "YouTube"],
    ],
    state.source,
  );
  const range = select(
    [["today", "Today"], ["7d", "Last 7 days"], ["30d", "Last 30 days"], ["custom", "Custom"]],
    state.range,
  );
  const from = el("input", { type: "date", value: state.from });
  const to = el("input", { type: "date", value: state.to });
  const custom = el("span", { class: "inline" }, labeled("From", from), labeled("To", to));
  custom.hidden = state.range !== "custom";

  let view;
  const apply = () => {
    state.type = type.value;
    state.source = source.value;
    state.range = range.value;
    state.from = from.value;
    state.to = to.value;
    custom.hidden = state.range !== "custom";
    view.reload();
  };
  for (const c of [type, source, range, from, to]) c.addEventListener("change", apply);

  // ---- sessions under one day row ----

  function sessionsPanel(row, r) {
    const dayFrom = dateInputToMs(row.local_date);
    const dayTo = dateInputToMs(row.local_date, 1);
    // Stay inside the chosen range even at its edges.
    return sessionsList({ subject_id: row.subject_id, service: state.source || null, from_ms: Math.max(dayFrom, r.from), to_ms: Math.min(dayTo, r.to) }, "No sessions found for this day.");
  }

  /** Sessions of `query` (media_sessions without paging), newest first, with "Show more". */
  function sessionsList(query, emptyText) {
    const holder = el("div", {}, el("p", { class: "muted" }, "Loading sessions…"));
    let offset = 0;
    let shown = [];

    async function load() {
      try {
        const page = await api.mediaSessions({ ...query, limit: SESSION_PAGE, offset });
        shown = shown.concat(page.items);
        offset += page.items.length;
        const parts = [];
        if (shown.length === 0) parts.push(el("p", { class: "muted" }, emptyText));
        else parts.push(table(SESSION_COLUMNS, shown));
        if (offset < page.total) {
          const more = el("button", { type: "button" }, `Show more (${page.total - offset} left)`);
          more.addEventListener("click", () => {
            more.disabled = true;
            load();
          });
          parts.push(el("div", { class: "pager" }, more));
        }
        const estimates = new Set(shown.filter((s) => s.confidence === "estimated")
          .map((s) => IMPORT_ESTIMATES[s.service] || ESTIMATED_HELP));
        for (const explanation of estimates) parts.push(el("p", { class: "muted" }, explanation));
        holder.replaceChildren(...parts);
      } catch (err) {
        const d = describeError(err);
        holder.replaceChildren(el("p", { class: "notice err", role: "alert" }, `${d.title}: ${d.text}`));
      }
    }
    load();
    return holder;
  }

  // ---- the per-day list ----

  function dailyTable(daily, r) {
    const details = new WeakMap();
    const columns = [
      { label: "Day", class: "nowrap", render: (row) => row.local_date },
      { label: "Name", render: (row) => row.name },
      { label: "Type", render: (row) => badge(TYPE_NAMES[row.media_type] || row.media_type, "info") },
      { label: "Time", class: "num", render: (row) => formatDuration(row.total_ms) },
      { label: "Sessions", class: "num", render: (row) => row.session_count },
      { label: "Played", render: (row) => itemText(row.media_type, row.item_count) },
      {
        label: "Apps",
        render: (row) => {
          const servers = (row.services || []).filter((s) => s !== "windows");
          const devices = row.devices || [];
          const parts = [...row.apps];
          if (servers.length) parts.push(servers.map(serviceName).join(", ") + (devices.length ? ` · ${devices.join(", ")}` : ""));
          else if (devices.length) parts.push(devices.join(", "));
          return parts.join(", ");
        },
      },
    ];
    return table(columns, daily.rows, {
      onRowClick(row, tr) {
        const existing = details.get(tr);
        if (existing) {
          existing.remove();
          details.delete(tr);
          tr.removeAttribute("aria-expanded");
          tr.classList.remove("selected");
          return;
        }
        const cell = el("td", { colSpan: columns.length }, sessionsPanel(row, r));
        const detail = el("tr", { class: "detail-row" }, cell);
        tr.after(detail);
        details.set(tr, detail);
        tr.setAttribute("aria-expanded", "true");
        tr.classList.add("selected");
      },
    });
  }

  // ---- the library: everything ever played, all time ----

  let refreshLibrary = () => {};

  /** Opens a row: the items of a show / artist / podcast, else its sessions. */
  function libraryDetail(row, reload) {
    const parts = [];
    if (GROUP_KINDS.has(row.subject_kind)) {
      parts.push(libraryList({ group_subject_id: row.subject_id }, true));
    } else if (row.last_played_utc_ms !== null && row.total_ms > 0) {
      // media_sessions reads at most 400 days: the ones up to the last play.
      const to = row.last_played_utc_ms + 1;
      parts.push(
        el("p", { class: "muted" }, `Sessions of the ${MAX_DAYS} days up to the last play.`),
        sessionsList({ subject_id: row.subject_id, service: null, from_ms: Math.max(0, to - MAX_DAYS * DAY_MS), to_ms: to }, "No sessions with a watch time."),
      );
    } else {
      parts.push(el("p", { class: "muted" }, "Views only: there are no sessions with a watch time."));
    }
    const subject = { id: row.subject_id, kind: row.subject_kind, display_name: row.name, merged_count: row.merged_count };
    parts.push(el("details", { class: "howto" }, el("summary", {}, "Merge with another entry"), mergeSection(subject, { onChanged: reload })));
    return el("div", { class: "library-detail" }, parts);
  }

  const LIBRARY_COLUMNS = [
    {
      label: "Name",
      render: (row) => el("span", {}, row.name, row.group_name && row.group_name !== row.name ? el("small", { class: "muted" }, ` · ${row.group_name}`) : null,
        row.merged_count ? el("small", { class: "muted" }, ` · ${plural(row.merged_count, "merged entry", "merged entries")}`) : null),
    },
    { label: "Type", render: (row) => badge(TYPE_NAMES[row.media_type] || row.media_type, "info") },
    { label: "Time", class: "num", render: (row) => (row.total_ms > 0 ? formatDuration(row.total_ms) : "") },
    { label: "Plays", class: "num", render: (row) => [row.play_count ? String(row.play_count) : "", row.view_count ? el("small", { class: "muted" }, ` ${plural(row.view_count, "view", "views")}`) : null] },
    { label: "Played", render: (row) => (row.item_count > 1 ? itemText(row.media_type, row.item_count) : "") },
    { label: "Last played", class: "nowrap", render: (row) => (row.playing_now ? badge("playing now", "ok") : row.last_played_utc_ms === null ? "" : formatTime(row.last_played_utc_ms).slice(0, 10)) },
    { label: "Services", render: (row) => (row.services || []).map(serviceName).join(", ") },
  ];

  /** A paged library table ("Load more"); rows open in place. */
  function libraryList(extra, nested) {
    const holder = el("div", {}, el("p", { class: "muted" }, "Loading…"));
    let rows = [];
    let total = 0;
    async function load(reset) {
      try {
        const page = await api.listMedia({
          // The filters apply to the top list; a group's items are all shown.
          media_types: !nested && library.type ? [library.type] : [],
          search: (!nested && library.search) || null,
          sort: nested ? "time" : library.sort,
          limit: LIBRARY_PAGE,
          offset: reset ? 0 : rows.length,
          ...extra,
        });
        rows = reset ? page.items : rows.concat(page.items);
        total = page.total;
        paint();
      } catch (err) {
        const d = describeError(err);
        holder.replaceChildren(el("p", { class: "notice err", role: "alert" }, `${d.title}: ${d.text}`));
      }
    }
    function paint() {
      if (rows.length === 0) {
        holder.replaceChildren(el("p", { class: "muted" }, nested ? "Nothing played." : library.search || library.type ? "Nothing matches." : "Nothing played yet."));
        return;
      }
      const details = new WeakMap();
      const grid = table(LIBRARY_COLUMNS, rows, {
        onRowClick(row, tr) {
          const existing = details.get(tr);
          if (existing) {
            existing.remove();
            details.delete(tr);
            tr.removeAttribute("aria-expanded");
            tr.classList.remove("selected");
            return;
          }
          // After a merge or a separation everything is counted anew.
          const detail = el("tr", { class: "detail-row" }, el("td", { colSpan: LIBRARY_COLUMNS.length }, libraryDetail(row, (message) => {
            refreshLibrary(message);
            view.reload();
          })));
          tr.after(detail);
          details.set(tr, detail);
          tr.setAttribute("aria-expanded", "true");
          tr.classList.add("selected");
        },
      });
      const parts = [grid];
      if (rows.length < total) {
        const more = el("button", { type: "button" }, `Load more (${total - rows.length} left)`);
        more.addEventListener("click", () => {
          more.disabled = true;
          load(false);
        });
        parts.push(el("div", { class: "pager" }, more));
      }
      holder.replaceChildren(...parts);
    }
    load(true);
    return holder;
  }

  // Built once and kept across reloads of the days above, so the search and
  // the opened rows stay.
  function librarySection() {
    const type = select(
      [["", "All"], ["show", "Shows"], ["movie", "Movies"], ["video", "Videos"], ["music", "Music"], ["podcast", "Podcasts"], ["audiobook", "Audiobooks"]],
      library.type,
    );
    const sort = select([["time", "Most time"], ["last_played", "Last played"], ["plays", "Most plays"], ["name", "Name"]], library.sort);
    const search = el("input", { type: "search", placeholder: "Name, show or artist", value: library.search, maxLength: 100 });
    const body = el("div", {});
    const note = el("p", { class: "notice ok", role: "status", hidden: true });
    const refresh = () => {
      Object.assign(library, { type: type.value, sort: sort.value, search: search.value.trim() });
      note.hidden = true;
      body.replaceChildren(libraryList({}, false));
    };
    refreshLibrary = (message) => {
      refresh();
      note.textContent = message;
      note.hidden = !message;
    };
    type.addEventListener("change", refresh);
    sort.addEventListener("change", refresh);
    search.addEventListener("change", refresh);
    refresh();
    return el("section", { class: "library", "aria-label": "Library" },
      el("div", { class: "section-head" }, el("h2", {}, "Library"), el("span", { class: "muted" }, "Everything played, all time")),
      el("div", { class: "toolbar library-tools" }, labeled("Type", type), labeled("Search", search), labeled("Sort", sort)),
      note,
      body,
      el("p", { class: "muted" }, "Select a row to see its episodes, tracks or sessions. Time is counted once when two sources saw the same playback; YouTube views have no watch time."));
  }
  const librarySectionNode = librarySection();

  function emptyHelp() {
    return el(
      "div",
      { class: "empty" },
      el("p", { class: "empty-title" }, "No media in this period"),
      el(
        "p",
        { class: "muted" },
        "2LogIt records shows, movies, videos and music from players that report to Windows (Spotify, the Media Player app, " +
          "browsers such as YouTube and Netflix tabs) and from video files you open in VLC, MPC-HC / MPC-BE, PotPlayer or mpv. Set up Jellyfin, Plex or Stremio under Settings > Media connections.",
      ),
      el(
        "p",
        { class: "muted" },
        "Your playback data stays on this PC. Pick a longer range or another type, and check Settings > Media " +
          "if you expected something here.",
      ),
    );
  }

  view = mountView(container, {
    title: "Media",
    toolbar: [labeled("Type", type), labeled("Source", source), labeled("Days", range), custom],
    async load(out) {
      let r;
      try {
        r = resolveRange();
      } catch (err) {
        out.append(el("p", { class: "notice err", role: "alert" }, err.message), librarySectionNode);
        return;
      }
      // YouTube views have no durations, so they live in their own table. They
      // only apply to videos (and YouTube Music) from the YouTube source.
      const wantViews = (state.type === "" || state.type === "video") && (state.source === "" || state.source === "youtube");
      const onlyViews = state.source === "youtube";
      const noViews = { rows: [], truncated: false };
      let viewsError = null;
      const [daily, status, views] = await Promise.all([
        onlyViews ? Promise.resolve({ rows: [], truncated: false }) : api.mediaDaily({ from_ms: r.from, to_ms: r.to, media_types: state.type ? [state.type] : [], service: state.source || null }),
        api.mediaStatus().catch(() => null),
        wantViews
          ? api.mediaViewsDaily({ from_ms: r.from, to_ms: r.to, media_types: state.type ? [state.type] : [] }).catch((err) => {
              viewsError = err;
              return noViews;
            })
          : Promise.resolve(noViews),
      ]);
      if (status) out.append(nowPlayingCard(status));
      if (daily.rows.some((row) => row.services?.includes("lastfm"))) out.append(lastfmCredit());
      if (daily.rows.length === 0 && views.rows.length === 0 && !viewsError) {
        out.append(el("div", { class: "section-head" }, el("h2", {}, "Watched and listened to, by day")), emptyHelp(), librarySectionNode);
        return;
      }
      if (!onlyViews) {
        const head = el("div", { class: "section-head" }, el("h2", {}, "Watched and listened to, by day"));
        out.append(head);
        if (daily.rows.length === 0) {
          out.append(el("p", { class: "muted" }, "Nothing with a watch time in this period."));
        } else {
          const total = daily.rows.reduce((sum, row) => sum + row.total_ms, 0);
          head.append(el("span", { class: "muted" }, `${plural(daily.rows.length, "row", "rows")}, ${formatDuration(total)} in total`));
          out.append(
            dailyTable(daily, r),
            el("p", { class: "muted" }, "Select a row to see its sessions and which durations are estimated."),
          );
          if (daily.truncated) {
            out.append(el("p", { class: "warn-text" }, "Only the newest rows are shown. Choose a shorter range or one type."));
          }
        }
      }
      if (wantViews) out.append(...viewsSection(views, viewsError));
      out.append(librarySectionNode);
    },
  });
}
