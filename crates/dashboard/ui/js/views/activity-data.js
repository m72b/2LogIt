import { api } from "../api.js";

const PAGE_SIZE = 500;

export async function spansBetween(from, to, kind) {
  const spans = [];
  let limit = PAGE_SIZE;
  let total;
  while (total === undefined || spans.length < total) {
    try {
      const page = await api.spans({ from_ms: from, to_ms: to, kind, limit, offset: spans.length });
      total ??= page.total;
      if (!page.items.length) break;
      spans.push(...page.items);
    } catch (error) {
      if (error?.code !== "response_too_large" || limit === 1) throw error;
      limit = Math.floor(limit / 2);
    }
  }
  return spans;
}

// The entries of a year (or any long period), month by month: a long history would need
// ever slower pages otherwise. Newest first, like spansBetween; an entry that crosses
// into the next month is kept once. onMonth(date) reports the month being read.
export async function spansByMonth(start, end, kinds, onMonth = () => {}) {
  const seen = new Set();
  const spans = [];
  let to = new Date(end);
  while (to > start) {
    const first = new Date(to.getFullYear(), to.getMonth(), 1);
    const from = new Date(Math.max(+start, +first < +to ? +first : +new Date(to.getFullYear(), to.getMonth() - 1, 1)));
    if (+from <= Date.now()) {
      onMonth(from);
      const pages = await Promise.all(kinds.map((kind) => spansBetween(+from, +to, kind)));
      for (const span of pages.flat()) {
        if (seen.has(span.id)) continue;
        seen.add(span.id);
        spans.push(span);
      }
    }
    to = from;
  }
  return spans;
}

const dayKey = (date) => `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, "0")}-${String(date.getDate()).padStart(2, "0")}`;

export async function dailyTotals(from, to, view) {
  const days = new Map();
  let day = new Date(from);
  while (+day < to) {
    const boundaries = [+day];
    const keys = [];
    while (keys.length < 400 && +day < to) {
      keys.push(dayKey(day));
      const next = +new Date(day.getFullYear(), day.getMonth(), day.getDate() + 1);
      day = new Date(Math.min(next, to));
      boundaries.push(+day);
    }
    const durations = await api.activityDaily({ day_boundaries_ms: boundaries, view });
    keys.forEach((key, i) => days.set(key, durations[i]));
  }
  return days;
}

export function dailyActivity(spans, from, to) {
  const intervals = new Map();
  const now = Date.now();
  for (const span of spans) {
    let start = Math.max(from, span.effective_start_utc_ms);
    const end = Math.min(to, span.effective_end_utc_ms ?? span.last_seen_utc_ms ?? now);
    while (start < end) {
      const date = new Date(start);
      const next = Math.min(new Date(date.getFullYear(), date.getMonth(), date.getDate() + 1).getTime(), end);
      const key = dayKey(date);
      if (!intervals.has(key)) intervals.set(key, []);
      intervals.get(key).push([start, next]);
      start = next;
    }
  }

  const days = new Map();
  for (const [key, rows] of intervals) {
    rows.sort((a, b) => a[0] - b[0]);
    let [start, end] = rows[0];
    let total = 0;
    for (const next of rows.slice(1)) {
      if (next[0] <= end) end = Math.max(end, next[1]);
      else {
        total += end - start;
        [start, end] = next;
      }
    }
    days.set(key, total + end - start);
  }
  return days;
}

export function dateKey(date) {
  return dayKey(date);
}

export function heatLevel(ms) {
  return ms <= 0 ? 0 : ms < 1800000 ? 1 : ms < 7200000 ? 2 : ms < 14400000 ? 3 : 4;
}

// Calendar colours: one step for every quarter of the day.
export function dayLevel(ms) {
  return ms <= 0 ? 0 : Math.min(4, Math.floor(dayFill(ms) * 4) + 1);
}

export function dayFill(ms) {
  return Math.min(1, Math.max(0, ms / 86_400_000));
}

export function missingCalendarParentStatus(span) {
  return span.parent_subject_excluded == null
    && (span.kind === "media_playback" || ["music_track", "tv_episode", "podcast_episode"].includes(span.effective_subject_kind));
}

export function calendarActivity(spans) {
  return spans.filter((span) => !span.excluded && span.status !== "merged"
    && span.parent_subject_excluded !== true && !missingCalendarParentStatus(span));
}

export function groupedActivity(spans, from, to, { separateAlbums = false } = {}) {
  const groups = new Map();
  const now = Date.now();
  for (const span of spans) {
    const start = Math.max(from, span.effective_start_utc_ms);
    const end = Math.min(to, span.effective_end_utc_ms ?? span.last_seen_utc_ms ?? now);
    if (start >= end) continue;
    const subject = span.effective_subject_id ?? JSON.stringify([span.effective_subject_kind ?? span.kind, span.effective_subject_name]);
    const key = separateAlbums && span.track_album ? JSON.stringify([subject, span.track_album.trim().normalize().toLowerCase()]) : subject;
    if (!groups.has(key)) groups.set(key, { span, intervals: [], fromGameLobby: false });
    const group = groups.get(key);
    if (separateAlbums && !group.span.track_album_artist && span.track_album_artist) {
      group.span = { ...group.span, track_album_artist: span.track_album_artist };
    }
    group.fromGameLobby ||= span.source_id === "gamelobby";
    group.intervals.push([start, end, span.end_reason === "paused"]);
  }
  for (const group of groups.values()) {
    const plays = group.span.kind === "media_playback" ? joinPlays(group.intervals, group.span.effective_subject_kind === "music_track") : null;
    group.intervals = mergeIntervals(group.intervals.map(([start, end]) => [start, end])).reverse();
    group.sessions = plays ? plays.reverse() : group.intervals; // what the lists show; intervals stay exact
    group.plays = group.sessions.length;
    group.duration = group.intervals.reduce((total, [start, end]) => total + end - start, 0);
  }
  return [...groups.values()].sort((a, b) => b.intervals[0][1] - a.intervals[0][1]);
}

const PLAY_GAP = 300_000; // ms: a shorter break does not end a play (as in the engine, ADR 0013)

/**
 * The plays [start, end] in the stretches [start, end, paused] of one item. One play seen by
 * two sources counts once; a song that starts again is a new play, unless it was only paused.
 */
function joinPlays(stretches, song) {
  const plays = [];
  let paused = false;
  for (const [start, end, pause] of [...stretches].sort((a, b) => a[0] - b[0])) {
    const last = plays.at(-1);
    const gap = last ? start - last[1] : Infinity;
    // Songs played back to back may overlap a little through rounding.
    if (gap < (song ? -2000 : 0) || (gap >= 0 && gap < PLAY_GAP && (!song || paused))) {
      if (end >= last[1]) {
        last[1] = end;
        paused = pause;
      }
    } else {
      plays.push([start, end]);
      paused = pause;
    }
  }
  return plays;
}

export function mergeIntervals(intervals) {
  const merged = [];
  for (const [start, end] of intervals.sort((a, b) => a[0] - b[0])) {
    const last = merged.at(-1);
    if (last && start <= last[1]) last[1] = Math.max(last[1], end);
    else merged.push([start, end]);
  }
  return merged;
}
