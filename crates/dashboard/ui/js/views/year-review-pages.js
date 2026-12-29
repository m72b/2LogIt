// The figures and the drawing of the year in review's pages (year-review.js shows them).
import { api } from "../api.js";
import { dateKey, dayLevel, mergeIntervals } from "./activity-data.js";
import { amber, artworkTile, ink, muted, rule, text } from "./export-paint.js";
import { episodeText, hasPoster, normalize, placeholders, shortTime } from "./highlights.js";

export const width = 1080;
export const height = 1920;
export const margin = 72;
export const inside = width - 2 * margin;
// The part of a page below its title.
const top = 250;
const bottom = 1862;
const gap = 24;
const quiet = "#34343a"; // Marks that are not the point.
const number = (value) => value.toLocaleString();
const count = (value, one, many) => number(value) + " " + (value === 1 ? one : many);
const longDate = (date) => date.toLocaleDateString(undefined, { day: "numeric", month: "long" });
export const sum = (intervals) => intervals.reduce((total, [start, end]) => total + end - start, 0);

// ---- figures

/** Busiest day and month, days with activity and the longest run of them. */
export function yearRecords(days, start, end) {
  const months = Array(12).fill(0);
  const result = { total: 0, active: 0, busiest: null, month: null, streak: null };
  let run = null;
  for (let date = new Date(start); date < end; date = new Date(date.getFullYear(), date.getMonth(), date.getDate() + 1)) {
    const ms = days.get(dateKey(date)) || 0;
    if (ms <= 0) {
      run = null;
      continue;
    }
    result.total += ms;
    result.active++;
    months[date.getMonth()] += ms;
    if (!result.busiest || ms > result.busiest.ms) result.busiest = { date, ms };
    run = run ? { ...run, to: date, days: run.days + 1 } : { from: date, to: date, days: 1 };
    if (!result.streak || run.days > result.streak.days) result.streak = run;
  }
  const best = months.indexOf(Math.max(...months));
  if (months[best] > 0) result.month = { index: best, ms: months[best], all: months };
  return result;
}

/** The longest single session of a game. */
export function longestSession(groups) {
  let best = null;
  for (const { span, intervals } of groups) {
    for (const [start, end] of intervals) {
      if (!best || end - start > best.ms) best = { name: span.effective_subject_name, subjectId: span.effective_subject_id, start, ms: end - start };
    }
  }
  return best;
}

/**
 * Entries that appear for the first time in the year, most played first. Null when
 * nothing older is known: then everything would be "new".
 */
export function newEntries(ranked, firstPlayed, start, end) {
  const known = [...firstPlayed.values()];
  if (!known.some((ms) => ms < start)) return null;
  return ranked.map((item) => ({ item, first: firstPlayed.get(item.subjectId ?? normalize(item.name)) }))
    .filter(({ first }) => first >= start && first < end);
}

async function allRows(load) {
  const rows = [];
  let limit = 500;
  while (true) {
    let page;
    try {
      page = await load({ limit, offset: rows.length });
    } catch (error) {
      if (error?.code !== "response_too_large" || limit === 1) throw error;
      limit = Math.floor(limit / 2);
      continue;
    }
    rows.push(...page.items);
    if (!page.items.length || rows.length >= page.total) return rows;
  }
}

// When every game and artist was played first, over the whole history.
export async function firstPlays() {
  const [games, artists] = await Promise.all([
    allRows((page) => api.games(page)),
    allRows((page) => api.listMedia({ media_types: ["music"], level: "group", sort: "time", ...page })),
  ]);
  const firsts = (rows, keyOf) => {
    const map = new Map();
    for (const row of rows) {
      const first = row.first_played_utc_ms;
      if (first != null) map.set(keyOf(row), Math.min(first, map.get(keyOf(row)) ?? Infinity));
    }
    return map;
  };
  return { game: firsts(games, (row) => row.subject_id), artist: firsts(artists, (row) => normalize(row.name)) };
}

// ---- drawing

const heading = (ctx, value, y) => text(ctx, value, margin, y, 32, ink, true, inside);

// Text over several lines; the last one is cut off. Returns where the next text goes.
function wrapped(ctx, value, x, y, size, color, bold, max, lines) {
  const words = value.trim().split(/\s+/);
  const font = () => { ctx.font = (bold ? "700 " : "600 ") + size + "px Inter, Segoe UI, sans-serif"; };
  font();
  // A long word gets smaller letters rather than being cut off.
  const longest = Math.max(...words.map((word) => ctx.measureText(word).width));
  if (longest > max) {
    size = Math.max(size * 0.6, Math.floor(size * max / longest));
    font();
  }
  const rows = [""];
  for (const word of words) {
    const longer = rows.at(-1) ? rows.at(-1) + " " + word : word;
    if (rows.at(-1) && rows.length < lines && ctx.measureText(longer).width > max) rows.push(word);
    else rows[rows.length - 1] = longer;
  }
  rows.forEach((row, i) => text(ctx, row, x, y + i * size * 1.25, size, color, bold, max));
  return y + rows.length * size * 1.25;
}

function panel(ctx, x, y, w, h) {
  ctx.fillStyle = "#121214";
  ctx.beginPath();
  ctx.roundRect(x, y, w, h, 16);
  ctx.fill();
}

// A whole cover in a rounded frame, with its place in the ranking in the corner.
function framed(ctx, art, id, item, rank, x, y, w, h) {
  art.place(id, item, x, y, w, h);
  panel(ctx, x, y, w, h);
  ctx.save();
  ctx.beginPath();
  ctx.roundRect(x, y, w, h, 16);
  ctx.clip();
  artworkTile(ctx, art.cover(id, item), placeholders[id], x, y, w, h);
  ctx.restore();
  if (!rank) return;
  const size = Math.max(44, Math.min(76, w * 0.16));
  ctx.fillStyle = "rgba(5, 5, 6, 0.86)";
  ctx.beginPath();
  ctx.roundRect(x + 10, y + 10, size, size, 12);
  ctx.fill();
  ctx.font = "700 " + Math.round(size * 0.62) + "px Inter, Segoe UI, sans-serif";
  ctx.fillStyle = amber;
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  ctx.fillText(String(rank), x + 10 + size / 2, y + 12 + size / 2);
}

// The first one large with the figures of the year beside it, the next four as blocks.
function feature(ctx, art, { id, items, label, note, stats }) {
  const rest = items.slice(1, 5);
  const [heroWidth, heroHeight, cardHeight] = [493, 740, 380];
  const rows = Math.ceil(rest.length / 2);
  const total = heroHeight + (rows ? 44 + rows * (cardHeight + gap) - gap : 0);
  const y = top + (bottom - top - total) / 2;
  const x = margin + heroWidth + 40;
  const beside = width - margin - x;
  framed(ctx, art, id, items[0], 1, margin, y, heroWidth, heroHeight);
  text(ctx, label, x, y + 8, 28, amber, false, beside);
  const next = wrapped(ctx, items[0].name, x, y + 52, 50, ink, true, beside, 4);
  if (note(items[0])) text(ctx, note(items[0]), x, next + 8, 30, muted, false, beside);
  const [step, figure] = stats.length > 1 ? [156, 66] : [184, 88];
  stats.forEach(([name, value], i) => {
    const line = y + heroHeight - (stats.length - 1 - i) * step - 1;
    wrapped(ctx, value, x, line - figure * 1.25 - 16, figure, amber, true, beside, 1);
    text(ctx, name, x, line - figure * 1.25 - 56, 30, muted, false, beside);
    rule(ctx, x, line, beside);
  });
  const card = (inside - gap) / 2;
  rest.forEach((item, i) => {
    const left = margin + i % 2 * (card + gap);
    const at = y + heroHeight + 44 + Math.floor(i / 2) * (cardHeight + gap);
    panel(ctx, left, at, card, cardHeight);
    framed(ctx, art, id, item, i + 2, left, at, 253, cardHeight);
    const after = wrapped(ctx, item.name, left + 273, at + 26, 28, ink, true, card - 287, 6);
    if (note(item)) wrapped(ctx, note(item), left + 273, after + 10, 25, muted, false, card - 287, 2);
  });
}

// Rows of a ranking; the text grows with them.
function list(ctx, art, id, rows, y, rowHeight, first = 1) {
  const size = Math.round(Math.max(24, Math.min(34, rowHeight * 0.235)));
  const small = Math.round(size * 0.78);
  const oneLine = rowHeight < 84;
  rows.forEach(({ item, note, value }, index) => {
    const at = y + index * rowHeight;
    const middle = at + rowHeight / 2;
    rule(ctx, margin, at, inside);
    text(ctx, String(index + first), margin, middle - size * 0.55, size, amber, true);
    const box = rowHeight - 16;
    const cover = art.cover(id, item);
    const wide = hasPoster(id) ? box * 1.2 : box;
    art.place(id, item, margin + 54, at + 8, wide, box);
    if (cover) artworkTile(ctx, cover, "", margin + 54, at + 8, wide, box);
    const x = margin + 54 + wide + 22;
    const valueWidth = value ? size * 5.4 : 0;
    const max = width - margin - valueWidth - x;
    if (note && !oneLine) {
      text(ctx, item.name, x, middle - size * 1.12, size, ink, true, max);
      text(ctx, note, x, middle + size * 0.18, small, muted, false, max);
    } else text(ctx, note ? item.name + " · " + note : item.name, x, middle - size * 0.55, size, ink, true, max);
    if (value) text(ctx, value, width - margin - valueWidth + 14, middle - size * 0.5, size - 2, ink, false, valueWidth - 14);
  });
}

// Two numbered blocks, the rest as rows. info(item): {note, value} below or beside the name.
function ranking(ctx, art, { id, items, label, info }, y, space) {
  const lead = items.slice(0, 2);
  const rest = items.slice(2);
  const large = space > 1200 || !rest.length;
  const block = lead.length === 1 ? (large ? 700 : 560) : (inside - gap) / 2;
  const cover = large ? Math.min(block, space - 58 - 158) : 230;
  const noted = large && lead.some((item) => info(item).long);
  const blockHeight = large ? cover + (noted ? 190 : 158) : cover;
  const rowHeight = rest.length ? Math.min(large ? 230 : 146, (space - 58 - blockHeight - 28) / rest.length) : 0;
  const total = 58 + blockHeight + (rest.length ? 28 + rest.length * rowHeight : 0);
  if (space > 1200) y += (space - total) / 2;
  heading(ctx, label, y);
  y += 58;
  lead.forEach((item, i) => {
    const { note, value } = info(item);
    const x = margin + i * (block + gap);
    if (large) {
      framed(ctx, art, id, item, i + 1, x, y, cover, cover);
      const after = wrapped(ctx, item.name, x, y + cover + 16, 36, ink, true, block, 2);
      wrapped(ctx, [note, value].filter(Boolean).join(" · "), x, after + 4, 26, muted, false, block, noted ? 2 : 1);
    } else {
      panel(ctx, x, y, block, cover);
      framed(ctx, art, id, item, i + 1, x, y, cover, cover);
      const column = block - cover - 34;
      let next = wrapped(ctx, item.name, x + cover + 20, y + 20, 29, ink, true, column, note ? 3 : 4) + 4;
      if (note) next = wrapped(ctx, note, x + cover + 20, next, 23, muted, false, column, info(item).long ? 2 : 1) + 3;
      text(ctx, value, x + cover + 20, next, 23, muted, false, column);
    }
  });
  list(ctx, art, id, rest.map((item) => ({ item, ...info(item) })), y + blockHeight + 28, rowHeight, 3);
}

function yearMap(ctx, days, start, end, colors, y) {
  const middle = new Date(start.getFullYear(), 6, 1);
  for (const [from, to] of [[start, middle], [middle, end]]) {
    const offset = from.getDay();
    const step = inside / 28; // Six months never touch more weeks.
    let index = offset;
    for (let date = new Date(from); date < to; date = new Date(date.getFullYear(), date.getMonth(), date.getDate() + 1)) {
      const x = margin + Math.floor(index / 7) * step;
      if (date.getDate() === 1) text(ctx, date.toLocaleDateString(undefined, { month: "short" }), x + (index % 7 ? step : 0), y, 20, muted);
      ctx.fillStyle = colors[dayLevel(days.get(dateKey(date)) || 0)];
      ctx.fillRect(x, y + 34 + (index % 7) * step, step - 4, step - 4);
      index++;
    }
    y += 34 + 7 * step + 26;
  }
}

// The picks of the year: posters large on top, artist, song and album in a row below.
function bestOf(ctx, art, best, records) {
  // Without a game, show or movie the artist takes the large place.
  const music = !best.some(([id]) => hasPoster(id)) && best.length > 2;
  const posters = best.filter(([id]) => hasPoster(id));
  const squares = best.filter(([id]) => !hasPoster(id));
  const half = (inside - gap) / 2;
  const caption = ([, label, item], x, y, max, size = 34) => {
    text(ctx, label + " of the year", x, y, 25, amber, false, max);
    const next = wrapped(ctx, item.name, x, y + 36, size, ink, true, max, 2);
    if (item.artist) text(ctx, item.artist, x, next + 4, 24, muted, false, max);
  };
  const captionHeight = 150;
  const posterHeight = half * 1.5;
  const tile = squares.length > 2 ? (inside - 2 * gap) / 3 : half;
  const heights = [posters.length ? posterHeight + (posters.length === 1 ? 0 : captionHeight) : 0, squares.length ? tile + (squares.length === 1 ? 0 : captionHeight) : 0].filter(Boolean);
  const from = 352;
  const free = Math.max(0, bottom - from - heights.reduce((total, h) => total + h, 0));
  const space = Math.min(96, free / (heights.length + 1));
  text(ctx, shortTime(records.total) + " of activity on " + count(records.active, "day", "days"), margin, 236, 44, ink, true, inside);
  let y = from - 24 + (free - space * (heights.length - 1)) / 2;
  if (posters.length) {
    const [first, ...others] = posters;
    framed(ctx, art, first[0], first[2], null, margin, y, half, posterHeight);
    if (posters.length === 1) caption(first, margin + half + 32, y + 12, half - 32, 50);
    else caption(first, margin, y + posterHeight + 18, half);
    const x = margin + half + gap;
    if (others.length === 1) {
      framed(ctx, art, others[0][0], others[0][2], null, x, y, half, posterHeight);
      caption(others[0], x, y + posterHeight + 18, half);
    } else if (others.length === 2) {
      // Two smaller posters beside the first one, as high as it is together.
      const h = (posterHeight - gap) / 2;
      others.forEach((pick, i) => {
        const at = y + i * (h + gap);
        framed(ctx, art, pick[0], pick[2], null, x, at, h / 1.5, h);
        caption(pick, x + h / 1.5 + 20, at + 8, half - h / 1.5 - 20, 32);
      });
    }
    y += heights[0] + space;
  }
  if (music) {
    const size = 640;
    const at = 352;
    framed(ctx, art, best[0][0], best[0][2], null, margin, at, size, size);
    caption(best[0], margin + size + 28, at + 12, inside - size - 28, 44);
    best.slice(1, 3).forEach((pick, i) => {
      const x = margin + i * (half + gap);
      framed(ctx, art, pick[0], pick[2], null, x, at + size + 60, half, half);
      caption(pick, x, at + size + 60 + half + 18, half);
    });
    return;
  }
  squares.forEach((pick, i) => {
    const x = margin + i * (tile + gap);
    framed(ctx, art, pick[0], pick[2], null, x, y, tile, tile);
    if (squares.length === 1) caption(pick, x + tile + 32, y + 12, half - 32, 50);
    else caption(pick, x, y + tile + 18, tile, squares.length > 2 ? 30 : 34);
  });
}

// Every month as a bar; only the most active one is coloured.
function monthBars(ctx, months, best, year, y, h) {
  const column = inside / 12;
  const longest = months[best];
  months.forEach((ms, month) => {
    const x = margin + month * column + 8;
    const bar = ms > 0 ? Math.max(6, ms / longest * h) : 3;
    ctx.fillStyle = month === best ? amber : quiet;
    ctx.beginPath();
    ctx.roundRect(x, y + h - bar, column - 16, bar, Math.min(8, bar / 2));
    ctx.fill();
    ctx.font = "600 23px Inter, Segoe UI, sans-serif";
    ctx.fillStyle = month === best ? ink : muted;
    ctx.textAlign = "center";
    ctx.textBaseline = "top";
    ctx.fillText(new Date(year, month, 1).toLocaleDateString(undefined, { month: "short" }), x + (column - 16) / 2, y + h + 16);
  });
}

// The year as a line of days with the streak marked on it.
function streakLine(ctx, streak, start, end, y, h) {
  const day = (date) => Math.round((date - start) / 86_400_000);
  const step = inside / day(end);
  ctx.fillStyle = quiet;
  ctx.beginPath();
  ctx.roundRect(margin, y, inside, h, 8);
  ctx.fill();
  ctx.fillStyle = amber;
  ctx.beginPath();
  ctx.roundRect(margin + day(streak.from) * step, y, Math.max(6, streak.days * step), h, 8);
  ctx.fill();
}

// ---- pages: {name, entries: [{id, item}] with pictures, lines: the text for screen readers, draw}

// lists: {artist, song, movie}, each {on, count, items}: what the user chose to show.
export function buildPages({ start, end, days, ranks, firsts, records, times, lists: chosen }) {
  const { ranked } = ranks;
  const pages = [];
  const add = (name, entries, lines, draw) => pages.push({ name, entries, lines, draw });
  const entry = (id) => (item) => ({ id, item });
  const names = (items) => items.map((item) => item.name).join(", ");

  if (records.total > 0) {
    const kinds = [["Games", times.game], ["Music", times.music], ["Movies and shows", times.video]].filter(([, ms]) => ms > 0);
    add("Your year", [], [shortTime(records.total) + " of activity on " + count(records.active, "day", "days"),
      ...kinds.map(([label, ms]) => label + ": " + shortTime(ms))], (ctx, art) => {
      text(ctx, shortTime(records.total), margin, 270, 132, amber, true, inside);
      text(ctx, "of activity on " + count(records.active, "day", "days"), margin, 426, 38, ink, false, inside);
      kinds.forEach(([label, ms], i) => {
        const column = inside / 3;
        rule(ctx, margin + i * column, 580, column - 24);
        text(ctx, label, margin + i * column, 604, 25, muted, false, column - 24);
        text(ctx, shortTime(ms), margin + i * column, 644, 44, ink, true, column - 24);
      });
      yearMap(ctx, days, start, end, art.colors, 880);
      text(ctx, "Less", margin, 1540, 22, muted);
      art.colors.forEach((color, i) => {
        ctx.fillStyle = color;
        ctx.fillRect(margin + 66 + 34 * i, 1542, 24, 24);
      });
      text(ctx, "More", margin + 246, 1540, 22, muted);
    });
  }

  if (ranked.game.length) {
    const items = ranked.game.slice(0, 5);
    add("Games", items.map(entry("game")), ["Game of the year: " + items[0].name + ", " + shortTime(items[0].duration) + " played",
      count(ranked.game.length, "game", "games") + " played", "Top games: " + names(items)], (ctx, art) => {
      feature(ctx, art, { id: "game", items, label: "Game of the year", note: (item) => shortTime(item.duration) + " played",
        stats: [["Games played", number(ranked.game.length)], ["Time in games", shortTime(times.game)]] });
    });
  }

  const lists = [["artist", "artist"], ["song", "song"]].filter(([id]) => chosen[id].on && chosen[id].items.length).map(([id, name]) => {
    const items = chosen[id].items.slice(0, chosen[id].count);
    return { id, items, label: items.length === 1 ? "Top " + name : "Top " + items.length + " " + name + "s" };
  });
  if (lists.length) {
    add("Music", lists.flatMap(({ id, items }) => items.map(entry(id))), lists.map(({ label, items }) => label + ": " + names(items)), (ctx, art) => {
      const space = (bottom - 226 - (lists.length - 1) * 30) / lists.length;
      const info = (item) => ({ note: item.artist, value: shortTime(item.duration) });
      lists.forEach((part, i) => ranking(ctx, art, { ...part, info }, 226 + i * (space + 30), space));
    });
  }

  if (ranks.albums.length) {
    const albums = ranks.albums.slice(0, 9);
    add("Albums", albums.map(entry("album")), ["Most played albums: " + albums.map((a) => a.name + (a.artist ? " by " + a.artist : "")).join(", ")], (ctx, art) => {
      // Wider than the other pages and spread over the whole height.
      const side = 44;
      const columns = Math.ceil(Math.sqrt(albums.length));
      const rows = Math.ceil(albums.length / columns);
      const tile = Math.min(760, (width - 2 * side - (columns - 1) * 30) / columns);
      const caption = 128;
      const pitch = Math.min(tile + caption + 110, (bottom - 236) / rows);
      const from = 236 + (bottom - 236 - rows * pitch) / 2 + (pitch - tile - caption) / 2;
      albums.forEach((album, i) => {
        const line = Math.floor(i / columns);
        const inRow = Math.min(columns, albums.length - line * columns);
        const x = (width - inRow * tile - (inRow - 1) * 30) / 2 + i % columns * (tile + 30);
        const y = from + line * pitch;
        art.place("album", album, x, y, tile, tile);
        artworkTile(ctx, art.album(album), "Album", x, y, tile);
        const after = wrapped(ctx, album.name, x, y + tile + 14, 29, ink, true, tile, 2);
        text(ctx, album.artist || "", x, after + 4, 25, muted, false, tile);
      });
    });
  }

  // Shows are ordered by the time watched, like games.
  const shows = ranked.show.slice(0, 5);
  if (shows.length) {
    const episodes = ranked.show.reduce((total, item) => total + item.episodes, 0);
    const watched = ranked.show.reduce((total, item) => total + item.duration, 0);
    const info = (item) => shortTime(item.duration) + (item.episodes ? " · " + episodeText(item.episodes) : "");
    const stats = [["Shows watched", number(ranked.show.length)], ...(episodes ? [["Episodes watched", number(episodes)]] : []), ["Time in shows", shortTime(watched)]];
    add("Shows", shows.map(entry("show")), ["Show of the year: " + shows[0].name + ", " + info(shows[0]),
      ...stats.map(([label, value]) => label + ": " + value), "Top shows: " + names(shows)], (ctx, art) => {
      feature(ctx, art, { id: "show", items: shows, label: "Show of the year", note: info, stats });
    });
  }

  const movies = chosen.movie.items.slice(0, chosen.movie.count);
  if (movies.length) {
    add("Movies", movies.map(entry("movie")), ["Movie of the year: " + movies[0].name,
      count(ranked.movie.length, "movie", "movies") + " watched", "Top movies: " + names(movies)], (ctx, art) => {
      feature(ctx, art, { id: "movie", items: movies, label: "Movie of the year", note: () => "",
        stats: [["Movies watched", number(ranked.movie.length)]] });
    });
  }

  const session = longestSession(ranks.groups.game);
  if (records.total > 0) {
    const month = new Date(start.getFullYear(), records.month.index, 1).toLocaleDateString(undefined, { month: "long" });
    const { streak, busiest } = records;
    const rows = [
      ["Busiest day", longDate(busiest.date), shortTime(busiest.ms) + " of activity"],
      ["Most active month", month, shortTime(records.month.ms) + " of activity"],
      ["Longest streak", count(streak.days, "day", "days") + " in a row", streak.days > 1 ? longDate(streak.from) + " to " + longDate(streak.to) : longDate(streak.from)],
      ...(session ? [["Longest gaming session", shortTime(session.ms), session.name + ", " + longDate(new Date(session.start))]] : []),
    ];
    const game = session && ranked.game.find((item) => item.subjectId === session.subjectId);
    add("Records", game ? [{ id: "game", item: game }] : [], rows.map(([label, value, note]) => label + ": " + value + ", " + note), (ctx, art) => {
      const right = (value, y, size, color) => {
        ctx.font = "600 " + size + "px Inter, Segoe UI, sans-serif";
        text(ctx, value, width - margin - ctx.measureText(value).width, y, size, color);
      };
      text(ctx, "Most active month", margin, 252, 30, muted);
      text(ctx, month, margin, 296, 104, amber, true, 640);
      right(shortTime(records.month.ms), 344, 44, ink);
      monthBars(ctx, records.month.all, records.month.index, start.getFullYear(), 476, 352);

      rule(ctx, margin, 936, inside);
      text(ctx, "Longest streak", margin, 976, 30, muted);
      text(ctx, count(streak.days, "day", "days"), margin, 1018, 72, ink, true, inside / 2);
      right(rows[2][2], 1052, 30, muted);
      streakLine(ctx, streak, start, end, 1136, 48);

      rule(ctx, margin, 1248, inside);
      const y = 1296;
      const record = (label, value, lines, x, max) => {
        text(ctx, label, x, y, 30, muted, false, max);
        let next = wrapped(ctx, value, x, y + 44, 60, ink, true, max, 2) + 8;
        for (const line of lines) next = wrapped(ctx, line, x, next, 30, muted, false, max, 2);
      };
      if (!session) return record("Busiest day", longDate(busiest.date), [shortTime(busiest.ms) + " of activity"], margin, inside);
      framed(ctx, art, "game", game || { name: session.name }, null, margin, y, 340, 510);
      record("Longest gaming session", shortTime(session.ms), [session.name, longDate(new Date(session.start))], margin + 380, inside - 380);
      const second = y + 274;
      rule(ctx, margin + 380, second - 30, inside - 380);
      text(ctx, "Busiest day", margin + 380, second, 30, muted);
      const after = wrapped(ctx, longDate(busiest.date), margin + 380, second + 44, 60, ink, true, inside - 380, 1);
      text(ctx, shortTime(busiest.ms) + " of activity", margin + 380, after + 8, 30, muted);
    });
  }

  const fresh = firsts ? {
    game: newEntries(ranked.game, firsts.game, +start, +end),
    artist: newEntries(ranked.artist, firsts.artist, +start, +end),
  } : {};
  const parts = [["game", "New games"], ["artist", "New artists"]].filter(([id]) => fresh[id]?.length);
  if (parts.length) {
    add("New this year", parts.flatMap(([id]) => fresh[id].slice(0, 5).map(({ item }) => ({ id, item }))),
      parts.map(([id, label]) => count(fresh[id].length, label.slice(0, -1).toLowerCase(), label.toLowerCase()) + ": " + names(fresh[id].slice(0, 5).map(({ item }) => item))),
      (ctx, art) => {
        const space = (bottom - 226 - (parts.length - 1) * 30) / parts.length;
        parts.forEach(([id, label], i) => {
          const items = fresh[id].slice(0, 5).map(({ item }) => item);
          const first = new Map(fresh[id].map(({ item, first: ms }) => [item, ms]));
          const info = (item) => ({ note: "First played on " + longDate(new Date(first.get(item))), value: shortTime(item.duration), long: true });
          let y = 226 + i * (space + 30);
          if (parts.length > 1) return ranking(ctx, art, { id, items, label: count(fresh[id].length, label.slice(0, -1).toLowerCase(), label.toLowerCase()), info }, y, space);
          // Alone on the page: the number leads.
          text(ctx, number(fresh[id].length), margin, y, 120, amber, true, inside);
          ctx.font = "700 120px Inter, Segoe UI, sans-serif";
          text(ctx, (fresh[id].length === 1 ? label.slice(0, -1) : label).toLowerCase(), margin + ctx.measureText(number(fresh[id].length)).width + 24, y + 65, 40, ink, true, 460);
          y += 180;
          return ranking(ctx, art, { id, items, label: "Most played of them", info }, y, bottom - y);
        });
      });
  }

  const best = [
    ["game", "Game", ranked.game[0]], ["artist", "Artist", chosen.artist.items[0]], ["song", "Song", chosen.song.items[0]],
    ["album", "Album", ranks.albums[0]], ["show", "Show", shows[0]], ["movie", "Movie", movies[0]],
  ].filter(([, , item]) => item);
  if (best.length > 1) {
    add("The best of it", best.map(([id, , item]) => ({ id, item })), best.map(([, label, item]) => label + " of the year: " + item.name), (ctx, art) => {
      bestOf(ctx, art, best, records);
    });
  }
  return pages;
}
