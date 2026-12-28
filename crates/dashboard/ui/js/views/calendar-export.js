import { el, labeled, select } from "../dom.js";
import { api, describeError } from "../api.js";
import { formatDuration } from "../format.js";
import { calendarActivity, dateKey, dayFill, dayLevel, groupedActivity, mergeIntervals } from "./activity-data.js";
import { musicBrainzPicker, savedRelease } from "./musicbrainz-picker.js";
import { customCoverPicker } from "./custom-cover-picker.js";
import { artistImagePicker } from "./artist-image-picker.js";

const weekdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const ink = "#f4f5f7";
const muted = "#c0c4cd";
const amber = "#f5a623";
const margin = 56;
const maxTop = 20;
const maxAlbums = 50;
const topStorageKey = "2logit.calendar-export.top";
// The movie and show the user picked for a week, month or year.
const pickStorageKey = "2logit.calendar-export.picks";
const exportSizes = {
  auto: { label: "Fit content", width: 1080 },
  phone: { label: "Phone (9:16)", width: 1080, height: 1920 },
  post: { label: "Post (4:5)", width: 1080, height: 1350 },
  wide: { label: "Wide (16:9)", width: 1920, height: 1080 },
};
const normalize = (value) => value.trim().normalize().toLowerCase();
const albumKey = ({ name, artist }) => JSON.stringify(["album", normalize(name), normalize(artist || "")]);
const highlightKey = (id, item) => id === "album" ? albumKey(item)
  : ["game", "movie", "show"].includes(id) ? JSON.stringify([id, item.subjectId ?? normalize(item.name)])
  : JSON.stringify([id, normalize(item.name), normalize(item.artist || "")]);
const placeholders = { song: "Track", artist: "Artist", album: "Album", game: "Game", movie: "Movie", show: "Show" };
// Shown with tall posters rather than square covers.
const hasPoster = (id) => ["game", "movie", "show"].includes(id);
const artistPhotoKey = (item) => JSON.stringify(["artist-photo", normalize(item.name)]);

// How many entries each ranking shows, remembered on this PC.
function savedChoices(storageKey) {
  try {
    return JSON.parse(localStorage.getItem(storageKey)) || {};
  } catch {
    return {};
  }
}

function saveChoices(storageKey, choices) {
  try {
    localStorage.setItem(storageKey, JSON.stringify(choices));
  } catch {
    // The choice still applies to this export.
  }
}

function topCount(value, max = maxTop) {
  const count = Math.round(Number(value));
  return Number.isFinite(count) && count >= 1 ? Math.min(count, max) : null;
}

// A thin amber line that fades out, like the dividers in the app.
function rule(ctx, x, y, width) {
  const line = ctx.createLinearGradient(x, 0, x + width, 0);
  line.addColorStop(0, "rgba(255, 181, 71, 0.5)");
  line.addColorStop(0.55, "rgba(217, 119, 6, 0.3)");
  line.addColorStop(1, "rgba(225, 75, 66, 0.12)");
  ctx.fillStyle = line;
  ctx.fillRect(x, y, width, 1);
}

// `covers` is a layered store: picked (a release the user chose), local (exportable
// covers kept by 2LogIt) and online (fetched on request). get() answers in that order.
function layeredCovers() {
  const picked = new Map();
  const local = new Map();
  const online = new Map();
  return {
    picked, local, online,
    get: (key) => picked.get(key) || local.get(key) || online.get(key),
  };
}

function coverFor(covers, custom, id, item, inRanking = false) {
  if (id === "artist" && inRanking) {
    // The image the user chose, the photo, or an album of theirs.
    return custom.get(artistPhotoKey(item)) || covers.get(artistPhotoKey(item)) || (item.cover && albumCover(covers, custom, item.cover));
  }
  const key = highlightKey(id, item);
  const keys = [key];
  if (id === "song" && item.cover) keys.push(albumKey(item.cover));
  if (id === "artist") keys.push(artistPhotoKey(item));
  // The user's own cover beats a picked release, which beats a local cover, which beats an online one.
  for (const tier of [custom, covers.picked, covers.local, covers.online]) {
    for (const candidate of keys) {
      const found = tier.get(candidate);
      if (found) return found;
    }
  }
}

function albumCover(covers, custom, album) {
  const key = albumKey(album);
  return custom.get(key) || covers.get(key);
}

function shortTime(ms) {
  const minutes = Math.floor(ms / 60000);
  if (!minutes) return "less than 1m";
  const hours = Math.floor(minutes / 60);
  return (hours ? hours + "h " : "") + minutes % 60 + "m";
}

const episodeText = (count) => count + (count === 1 ? " episode" : " episodes");

// The line below a game, movie or show. Movies have none: their time is not shown.
function posterInfo(id, item) {
  if (id === "movie") return "";
  if (id === "show" && item.episodes) return episodeText(item.episodes) + " watched (" + shortTime(item.duration) + ")";
  const time = shortTime(item.duration) + (id === "game" ? " played" : " watched");
  return time[0].toUpperCase() + time.slice(1);
}

// An episode counts as watched once more than half of it was played. Without a known
// length, the usual length of the show's other episodes is used, or 20 minutes.
function watchedEpisodes(groups, spans) {
  const lengths = new Map();
  const showLengths = new Map();
  for (const span of spans) {
    if (!(span.episode_length_ms > 0) || lengths.has(span.effective_subject_id)) continue;
    lengths.set(span.effective_subject_id, span.episode_length_ms);
    if (!showLengths.has(span.show_subject_id)) showLengths.set(span.show_subject_id, []);
    showLengths.get(span.show_subject_id).push(span.episode_length_ms);
  }
  for (const known of showLengths.values()) known.sort((a, b) => a - b);
  return groups.filter(({ span, duration }) => {
    const known = showLengths.get(span.show_subject_id);
    const length = lengths.get(span.effective_subject_id) ?? known?.[Math.floor(known.length / 2)] ?? 20 * 60000;
    return duration > length / 2;
  });
}

// Track subject ids behind a ranked item, most played first. They only locate local
// covers; they never change how anything is ranked.
function trackTime(tracks, group) {
  const id = group.span.effective_subject_id;
  if (id == null || group.span.effective_subject_kind !== "music_track") return;
  tracks.set(id, (tracks.get(id) || 0) + (group.duration || 0));
}

function sortedTrackIds(tracks) {
  return [...tracks].sort((a, b) => b[1] - a[1]).map(([id]) => id);
}

function rank(groups, identity) {
  const entries = new Map();
  for (const group of groups) {
    const item = identity(group.span, group);
    if (!item?.name) continue;
    const key = JSON.stringify([normalize(item.name), normalize(item.artist || ""), item.subjectId ?? null]);
    if (!entries.has(key)) entries.set(key, { ...item, intervals: [], tracks: new Map() });
    const entry = entries.get(key);
    entry.cover ||= item.cover;
    entry.fromGameLobby ||= item.fromGameLobby;
    entry.intervals.push(...group.intervals);
    trackTime(entry.tracks, group);
  }
  return [...entries.values()].map(({ intervals, tracks, ...item }) => ({
    ...item,
    trackIds: sortedTrackIds(tracks),
    duration: mergeIntervals(intervals).reduce((total, [start, end]) => total + end - start, 0),
  })).sort((a, b) => b.duration - a.duration || a.name.localeCompare(b.name));
}

export function calendarHighlights(spans, start, end) {
  const eligible = calendarActivity(spans);
  const music = eligible.filter((span) =>
    span.kind === "media_playback" && span.effective_subject_kind === "music_track"
    && (span.track_artist?.trim() || span.track_album?.trim() || span.track_album_artist?.trim()));
  const songs = groupedActivity(music, +start, +end, { separateAlbums: true })
    .map((group) => {
      const span = group.span;
      const name = span.effective_subject_name || "";
      const split = name.indexOf(" - ");
      const artist = span.track_artist?.trim() || (split > 0 ? name.slice(0, split).trim() : span.track_album_artist?.trim() || "");
      const prefix = artist + " - ";
      const track = artist && normalize(name.slice(0, prefix.length - 3)) === normalize(artist) && name.slice(prefix.length - 3, prefix.length) === " - "
        ? name.slice(prefix.length) : name;
      return { ...group, span: { ...span, track, artist } };
    });
  const games = groupedActivity(eligible.filter((span) => span.kind === "game_session"), +start, +end);
  const films = groupedActivity(eligible.filter((span) => span.effective_subject_kind === "movie"), +start, +end);
  const episodeSpans = eligible.filter((span) => span.effective_subject_kind === "tv_episode" && span.show_name);
  const episodes = watchedEpisodes(groupedActivity(episodeSpans, +start, +end), episodeSpans);
  const episodeCounts = new Map();
  for (const { span } of episodes) {
    episodeCounts.set(span.show_subject_id, (episodeCounts.get(span.show_subject_id) || 0) + (span.episode_count || 1));
  }
  // Some players only report the show, not the episode.
  const wholeShows = groupedActivity(eligible.filter((span) => span.effective_subject_kind === "tv_show"), +start, +end);
  const albumOf = (span) => ({
    name: span.track_album?.trim(),
    artist: span.track_album_artist?.trim() || span.artist,
  });
  const albums = rank(songs, albumOf);
  const albumTracks = new Map();
  for (const group of songs) {
    const album = albumOf(group.span);
    if (!album.name) continue;
    const key = albumKey({ name: album.name, artist: album.artist });
    if (!albumTracks.has(key)) albumTracks.set(key, new Map());
    trackTime(albumTracks.get(key), group);
  }
  for (const [key, tracks] of albumTracks) albumTracks.set(key, sortedTrackIds(tracks));
  const coverOf = (span) => {
    const album = albumOf(span);
    return album.name && album.artist ? album : null;
  };
  // Everything watched in this period; the user can make any of it the pick.
  const movies = rank(films, (span) => ({ name: span.effective_subject_name, subjectId: span.effective_subject_id }));
  const shows = rank([...episodes, ...wholeShows], (span) => span.effective_subject_kind === "tv_show"
    ? { name: span.effective_subject_name, subjectId: span.effective_subject_id }
    : { name: span.show_name, subjectId: span.show_subject_id })
    .map((show) => ({ ...show, episodes: episodeCounts.get(show.subjectId) || 0 }));
  const top = {
    song: rank(songs, (span) => ({ name: span.track, artist: span.artist, cover: coverOf(span) })).slice(0, maxTop),
    artist: rank(songs, (span) => ({ name: span.artist, cover: coverOf(span) })).slice(0, maxTop),
    game: rank(games, (span, group) => ({
      name: span.effective_subject_name, subjectId: span.effective_subject_id, fromGameLobby: group.fromGameLobby,
    })).slice(0, maxTop),
    movie: movies.slice(0, maxTop),
    show: shows.slice(0, maxTop),
  };
  return {
    song: top.song[0],
    artist: top.artist[0],
    album: albums[0],
    game: top.game[0],
    movie: top.movie[0],
    show: top.show[0],
    albums: albums.slice(0, maxAlbums),
    albumTracks,
    top,
    watched: { movie: movies, show: shows },
  };
}

function artworkTile(ctx, image, label, x, y, tileWidth, tileHeight = tileWidth) {
  if (!image) {
    ctx.fillStyle = "#17171a";
    ctx.fillRect(x, y, tileWidth, tileHeight);
  }
  if (image) {
    const scale = Math.min(tileWidth / image.naturalWidth, tileHeight / image.naturalHeight);
    const w = image.naturalWidth * scale;
    const h = image.naturalHeight * scale;
    ctx.drawImage(image, x + (tileWidth - w) / 2, y + (tileHeight - h) / 2, w, h);
  } else {
    ctx.font = "600 17px Inter, Segoe UI, sans-serif";
    ctx.fillStyle = muted;
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.fillText(label, x + tileWidth / 2, y + tileHeight / 2);
  }
}

// "2LogIt" in the style of the app icon, drawn in every export.
const logo = new Image();
logo.src = "wordmark.svg";
const logoReady = logo.decode().catch(() => {});

function text(ctx, value, x, y, size, color, bold = false, max = Infinity) {
  ctx.font = (bold ? "700 " : "600 ") + size + "px Inter, Segoe UI, sans-serif";
  ctx.fillStyle = color;
  ctx.textAlign = "left";
  ctx.textBaseline = "top";
  const characters = Array.from(value);
  if (ctx.measureText(value).width > max) {
    while (characters.length && ctx.measureText(characters.join("") + "…").width > max) characters.pop();
    value = characters.join("") + "…";
  }
  ctx.fillText(value, x, y);
}

// The size of each album tile: fewer albums, bigger covers. In a fixed image size the
// columns are the ones that leave the covers largest once everything has to fit.
function albumLayout(count, inside, wide, height, otherHeight) {
  const gap = 12;
  const layout = (columns) => {
    const tile = Math.min(wide ? 560 : 640, Math.floor((inside - (columns - 1) * gap) / columns));
    const nameSize = Math.min(28, Math.max(13, Math.round(tile * 0.07)));
    const artistSize = Math.min(23, Math.max(11, Math.round(tile * 0.058)));
    const caption = nameSize + artistSize + 26;
    const row = tile + caption + gap;
    const total = 72 + Math.ceil(count / columns) * row;
    const scale = height ? Math.min(1, height / (otherHeight + total)) : 1;
    return { columns, tile, nameSize, artistSize, caption, row, gap, total, fit: tile * scale ** 2 };
  };
  if (!height) return layout(Math.ceil(Math.sqrt(count)));
  let best = layout(1);
  for (let columns = 2; columns <= Math.min(count, 14); columns++) {
    const next = layout(columns);
    if (next.fit > best.fit) best = next;
  }
  return best;
}

// The date in the middle of its day, on a see-through badge.
function dayNumber(ctx, value, centerX, centerY) {
  ctx.fillStyle = "rgba(10, 12, 16, 0.55)";
  ctx.beginPath();
  ctx.roundRect(centerX - 22, centerY - 15, 44, 30, 8);
  ctx.fill();
  ctx.font = "700 21px Inter, Segoe UI, sans-serif";
  ctx.fillStyle = ink;
  ctx.textAlign = "center";
  ctx.textBaseline = "alphabetic";
  // Centred on the digits themselves rather than on the line of text.
  const { actualBoundingBoxAscent: up, actualBoundingBoxDescent: down } = ctx.measureText(value);
  ctx.fillText(value, centerX, centerY + (up - down) / 2);
}

function chart(ctx, mode, cells, offset, y, colors, inside) {
  if (mode === "Year") {
    const columns = Math.ceil((cells.length + offset) / 7);
    const step = inside / columns;
    let lastMonth = -1;
    cells.forEach(({ date, ms }, i) => {
      const index = i + offset;
      const x = margin + Math.floor(index / 7) * step;
      if (date.getMonth() !== lastMonth) {
        lastMonth = date.getMonth();
        text(ctx, date.toLocaleDateString(undefined, { month: "short" }), x, y, 16, muted);
      }
      ctx.fillStyle = colors[dayLevel(ms)];
      ctx.fillRect(x, y + 32 + (index % 7) * step, step - 3, step - 3);
    });
    return y + 32 + 7 * step;
  }
  const step = inside / 7;
  weekdays.forEach((day, i) => text(ctx, day, margin + i * step + 10, y, 20, muted));
  if (mode === "Week") {
    cells.forEach(({ ms }, i) => {
      const x = margin + i * step + 10;
      const bar = dayFill(ms) * 145;
      ctx.fillStyle = colors[0];
      ctx.fillRect(x, y + 36, step - 20, 145);
      ctx.fillStyle = colors[dayLevel(ms)];
      ctx.fillRect(x, y + 181 - bar, step - 20, bar);
      text(ctx, formatDuration(ms), x, y + 195, 18, ink);
    });
    return y + 220;
  }
  cells.forEach(({ date, ms }, i) => {
    const index = i + offset;
    const x = margin + index % 7 * step;
    const row = y + 36 + Math.floor(index / 7) * 52;
    const fill = dayFill(ms) * 46;
    ctx.fillStyle = colors[0];
    ctx.fillRect(x, row, step - 6, 46);
    ctx.fillStyle = colors[dayLevel(ms)];
    ctx.fillRect(x, row + 46 - fill, step - 6, fill);
    dayNumber(ctx, String(date.getDate()), x + (step - 6) / 2, row + 23);
  });
  return y + 36 + 52 * Math.ceil((cells.length + offset) / 7);
}

function paint(canvas, { mode, title, cells, offset, size }, highlights, rankings, albums, covers, custom) {
  const ctx = canvas.getContext("2d");
  const wide = size === "wide";
  const { width, height } = exportSizes[size];
  const inside = width - 2 * margin;
  const theme = getComputedStyle(canvas);
  const colors = [0, 1, 2, 3, 4].map((level) => theme.getPropertyValue(`--heat-${level}`).trim());
  const chartBottom = mode === "Year" ? 164 + 32 + 7 * inside / Math.ceil((cells.length + offset) / 7)
    : mode === "Week" ? 384 : 200 + 52 * Math.ceil((cells.length + offset) / 7);
  const gap = 12;
  const highlightRow = 156;
  // Games, movies and shows get a large card with their whole poster.
  const posters = highlights.filter(({ id }) => hasPoster(id));
  const music = highlights.filter(({ id }) => !hasPoster(id));
  const coverHeight = 228;
  const posterRow = coverHeight + 24 + gap;
  const posterColumns = wide ? Math.max(1, posters.length) : 1;
  const postersHeight = Math.ceil(posters.length / posterColumns) * posterRow;
  const musicColumns = wide ? 3 : 2;
  const rankingHeader = 48;
  const rankingRow = (id) => hasPoster(id) ? 152 : 100;
  const rankingHeight = ({ id, items }) => rankingHeader + rankingRow(id) * items.length + gap;
  // Up to three lists side by side in the wide image, one below the other elsewhere.
  const rankingRows = [];
  for (let i = 0; i < rankings.length; i += wide ? 3 : 1) {
    const lists = rankings.slice(i, i + (wide ? 3 : 1));
    rankingRows.push({ lists, height: Math.max(...lists.map(rankingHeight)) });
  }
  const rankingsHeight = rankingRows.reduce((sum, row) => sum + row.height, 0);
  const otherHeight = Math.ceil(chartBottom + 124 + Math.ceil(music.length / musicColumns) * highlightRow
    + postersHeight + rankingsHeight);
  const albumGrid = albums.length ? albumLayout(albums.length, inside, wide, height, otherHeight) : null;
  const contentHeight = otherHeight + (albumGrid?.total ?? 0);
  canvas.width = width;
  canvas.height = height ?? contentHeight;
  ctx.fillStyle = "#050506";
  ctx.fillRect(0, 0, canvas.width, canvas.height);
  const scale = Math.min(1, canvas.height / contentHeight);
  ctx.translate((canvas.width - width * scale) / 2, (canvas.height - contentHeight * scale) / 2);
  ctx.scale(scale, scale);
  ctx.fillStyle = amber;
  ctx.fillRect(margin, 52, 28, 4);
  text(ctx, mode + " in activity", margin, 70, 45, ink, true, inside - 220);
  text(ctx, title, margin, 126, 24, muted);
  if (logo.naturalWidth) {
    const logoWidth = 176;
    ctx.drawImage(logo, width - margin - logoWidth, 74, logoWidth, logoWidth * logo.naturalHeight / logo.naturalWidth);
  }
  let y = chart(ctx, mode, cells, offset, 164, colors, inside) + 20;
  text(ctx, "Less", margin, y, 17, muted);
  colors.forEach((color, i) => {
    ctx.fillStyle = color;
    ctx.fillRect(margin + 50 + 24 * i, y, 17, 17);
  });
  text(ctx, "More", margin + 172, y, 17, muted);
  y += 44;

  const card = (inside - (musicColumns - 1) * gap) / musicColumns;
  music.forEach(({ id, label, item }, i) => {
    const x = margin + i % musicColumns * (card + gap);
    const top = y + Math.floor(i / musicColumns) * highlightRow;
    rule(ctx, x + 18, top, card - 36);
    const album = id === "artist" && item.cover ? albumCover(covers, custom, item.cover) : null;
    artworkTile(ctx, coverFor(covers, custom, id, item) || album, placeholders[id], x + 18, top + 18, 120);
    const textX = x + 156;
    const textWidth = card - 174;
    text(ctx, label, textX, top + 35, 17, amber, false, textWidth);
    text(ctx, item.name, textX, top + 63, 24, ink, true, textWidth);
    const info = [item.artist, formatDuration(item.duration)].filter(Boolean).join(" · ");
    text(ctx, info, textX, top + 98, 18, muted, false, textWidth);
  });
  y += Math.ceil(music.length / musicColumns) * highlightRow;

  const posterCard = (inside - (posterColumns - 1) * gap) / posterColumns;
  posters.forEach(({ id, label, item }, i) => {
    const x = margin + i % posterColumns * (posterCard + gap);
    const top = y + Math.floor(i / posterColumns) * posterRow;
    const cover = coverFor(covers, custom, id, item);
    const coverWidth = cover ? Math.min(440, posterCard * 0.55, coverHeight * cover.naturalWidth / cover.naturalHeight) : 152;
    rule(ctx, x + 18, top, posterCard - 36);
    artworkTile(ctx, cover, placeholders[id], x + 18, top + 18, coverWidth, coverHeight);
    const textX = x + coverWidth + 42;
    const textWidth = x + posterCard - textX - 18;
    const info = posterInfo(id, item);
    const textY = top + (info ? 84 : 102);
    text(ctx, label, textX, textY, 18, amber, false, textWidth);
    text(ctx, item.name, textX, textY + 30, 28, ink, true, textWidth);
    if (info) text(ctx, info, textX, textY + 72, 20, muted, false, textWidth);
  });
  y += postersHeight;

  let rankingY = y;
  const placed = rankingRows.flatMap(({ lists, height: rowsHeight }) => {
    const listY = rankingY;
    rankingY += rowsHeight;
    const listWidth = (inside - gap * (lists.length - 1)) / lists.length;
    return lists.map((list, column) => ({ ...list, label: list.label, items: list.items, rankingWidth: listWidth, x: margin + column * (listWidth + gap), listY }));
  });
  for (const { id, label, items, rankingWidth, x, listY } of placed) {
    const rowHeight = rankingRow(id);
    const timeX = x + rankingWidth - 108;
    text(ctx, label, x + 18, listY + 13, 25, ink, true);
    // Movies show no time; shows have theirs next to the episode count.
    const timed = id !== "movie" && id !== "show";
    if (timed) text(ctx, "Time spent", timeX, listY + 18, 17, muted);
    for (const [index, item] of items.entries()) {
      const rowY = listY + rankingHeader + index * rowHeight;
      const middle = rowY + rowHeight / 2;
      rule(ctx, x + 18, rowY, rankingWidth - 36);
      text(ctx, String(index + 1), x + 18, middle - 11, 19, amber, true);
      const cover = coverFor(covers, custom, id, item, true);
      const ratio = cover ? cover.naturalWidth / cover.naturalHeight : hasPoster(id) ? 2 / 3 : 1;
      const posterWidth = Math.min(hasPoster(id) ? 148 : 84, (rowHeight - 16) * ratio);
      const posterHeight = Math.min(rowHeight - 16, posterWidth / ratio);
      if (cover) ctx.drawImage(cover, x + 48, middle - posterHeight / 2, posterWidth, posterHeight);
      const nameX = x + 66 + (hasPoster(id) ? posterWidth : 84);
      const nameWidth = (timed ? timeX - 14 : x + rankingWidth - 18) - nameX;
      const info = id === "show" ? posterInfo(id, item) : item.artist;
      text(ctx, item.name, nameX, middle - (info ? 25 : 12), 22, ink, true, nameWidth);
      if (info) text(ctx, info, nameX, middle + 5, 17, muted, false, nameWidth);
      if (timed) text(ctx, formatDuration(item.duration), timeX, middle - 12, 20, ink);
    }
  }
  y += rankingsHeight;

  if (albums.length) {
    rule(ctx, margin + 18, y, inside - 36);
    text(ctx, "Album grid", margin, y + 16, 28, ink, true);
    y += 62;
    const { columns, tile, nameSize, artistSize, caption, row } = albumGrid;
    albums.forEach((album, i) => {
      // Each row is centred, so a short last row does not look cut off.
      const line = Math.floor(i / columns);
      const inRow = Math.min(columns, albums.length - line * columns);
      const x = margin + (inside - inRow * tile - (inRow - 1) * gap) / 2 + i % columns * (tile + gap);
      const top = y + line * row;
      artworkTile(ctx, albumCover(covers, custom, album), "Cover unavailable", x, top, tile);
      text(ctx, album.name, x, top + tile + 10, nameSize, ink, true, tile);
      text(ctx, album.artist || "", x, top + tile + nameSize + 16, artistSize, muted, false, tile);
    });
  }
}

export function openCalendarExport(container, { mode, start, end, title, spans, days }) {
  const ranks = calendarHighlights(spans, start, end);
  const cells = [];
  for (let date = new Date(start); date < end; date.setDate(date.getDate() + 1)) {
    cells.push({ date: new Date(date), ms: days.get(dateKey(date)) || 0 });
  }
  const period = mode.toLowerCase();
  const size = select(Object.entries(exportSizes).map(([key, value]) => [key, value.label]), "auto");
  size.addEventListener("change", redraw);
  const selected = [];
  const options = Object.entries({ song: "Song", artist: "Artist", album: "Album", game: "Game", movie: "Movie", show: "Show" }).map(([id, name]) => {
    const label = name + " of the " + period;
    const input = el("input", { type: "checkbox", disabled: !ranks[id], onchange: redraw });
    const entry = { id, label, item: ranks[id], input };
    selected.push(entry);
    const option = el("label", {}, input, ranks[id] ? label : label + " · no data");
    const watched = ranks.watched[id];
    return watched?.length > 1 ? el("div", {}, option, watchedChoice(entry, watched)) : option;
  });

  // Any movie or show watched in this period can be the pick, whatever its time.
  function watchedChoice(entry, watched) {
    const picks = savedChoices(pickStorageKey);
    const slot = JSON.stringify([entry.id, period, dateKey(start)]);
    const idOf = (item) => String(item.subjectId ?? item.name);
    const choice = select(watched.map((item) => [idOf(item), item.episodes ? item.name + " · " + episodeText(item.episodes) : item.name]), idOf(entry.item));
    choice.setAttribute("aria-label", entry.label);
    const apply = () => {
      entry.item = watched.find((item) => idOf(item) === choice.value) || watched[0];
    };
    if (watched.some((item) => idOf(item) === picks[slot])) choice.value = picks[slot];
    apply();
    choice.addEventListener("change", () => {
      apply();
      saveChoices(pickStorageKey, { ...savedChoices(pickStorageKey), [slot]: choice.value });
      entry.input.checked = true;
      redraw();
    });
    return el("div", { class: "watched-choice" }, choice);
  }
  const tops = savedChoices(topStorageKey);
  function saveTop(id, count) {
    tops[id] = count;
    saveChoices(topStorageKey, tops);
  }
  const rankings = Object.entries({ game: "games", song: "songs", artist: "artists", movie: "movies", show: "shows" }).map(([id, name]) => {
    const all = ranks.top[id];
    const input = el("input", { type: "checkbox", disabled: !all.length, onchange: redraw, "aria-label": "Top " + name });
    const number = el("input", { type: "number", min: 1, max: maxTop, step: 1, value: topCount(tops[id]) ?? 5, disabled: !all.length, "aria-label": "Number of top " + name });
    const ranking = { id, name, input, number, count: topCount(number.value) };
    Object.defineProperties(ranking, {
      items: { get: () => all.slice(0, ranking.count) },
      label: { get: () => ranking.items.length === 1 ? "Top " + name.slice(0, -1) : "Top " + ranking.items.length + " " + name },
    });
    number.addEventListener("input", () => {
      const count = topCount(number.value);
      if (!count) return;
      ranking.count = count;
      saveTop(id, count);
      input.checked = true;
      redraw();
    });
    number.addEventListener("change", () => { number.value = ranking.count; });
    return ranking;
  });
  const grid = el("input", { type: "checkbox", disabled: !ranks.albums.length, onchange: redraw, "aria-label": "Album grid" });
  let albumCount = topCount(tops.albums, maxAlbums) ?? 9;
  const albumNumber = el("input", { type: "number", min: 1, max: maxAlbums, step: 1, value: albumCount, disabled: !ranks.albums.length, "aria-label": "Number of albums in the grid" });
  albumNumber.addEventListener("input", () => {
    const count = topCount(albumNumber.value, maxAlbums);
    if (!count) return;
    albumCount = count;
    saveTop("albums", count);
    grid.checked = true;
    redraw();
  });
  albumNumber.addEventListener("change", () => { albumNumber.value = albumCount; });
  const gridAlbums = () => ranks.albums.slice(0, albumCount);
  const online = el("div", { class: "calendar-export-online", hidden: true });
  const progress = el("p", { class: "muted", role: "status" });
  const message = el("p", { class: "muted", role: "status" });
  const canvas = el("canvas", { role: "img", "aria-label": "Calendar export preview for " + title });
  const covers = layeredCovers();
  const picked = new Set();
  const picker = musicBrainzPicker((key, image) => {
    picked.add(key);
    covers.picked.set(key, image);
    redraw();
  });
  // Local song covers: only exportable ones are ever kept here. A cover that is not
  // exportable (Spotify) is treated as absent, so it can never reach the canvas.
  const localTried = new Set();
  const localById = new Map();
  const pendingLocal = new Set();
  const localQueue = [];
  let localRunning = 0;
  let localUnavailable = false;
  const custom = customCoverPicker(() => {
    if (dialog.open) redraw();
  });
  const artistImages = artistImagePicker({
    choices: (name) => api.calendarArtistChoices(name),
    save: (key, url) => custom.choose(key, url),
    chosen: (key) => custom.images.get(key),
  });
  let fetched = null; // Keys of the items the last lookup covered.
  const localGames = new Map();
  const load = el("button", { type: "button", onclick: loadArtwork }, "Fetch artwork");
  online.append(el("p", { class: "muted" }, "Sends track, artist, album, game, movie and show names from the selected parts of the export to MusicBrainz, Apple, Deezer, Wikipedia, Wikidata, Steam or Stremio's catalog as needed."), load, progress);
  const save = el("button", { type: "button", class: "primary", onclick: saveImage }, "Save PNG");
  const dialog = el("dialog", { class: "calendar-export-dialog", "aria-labelledby": "calendar-export-title",
    onclose: () => dialog.remove() },
  el("div", { class: "section-heading" }, el("h2", { id: "calendar-export-title" }, "Export " + period),
    el("button", { type: "button", onclick: () => dialog.close(), autofocus: true }, "Close")),
  el("div", { class: "calendar-export-layout" },
    el("div", { class: "calendar-export-options" }, el("fieldset", {},
      el("legend", {}, "Format"), labeled("Image size", size)),
    el("fieldset", {}, el("legend", {}, "Include in image"),
      options, el("div", { class: "ranking-option" }, el("label", {}, grid, "Grid of"), albumNumber,
        el("span", {}, ranks.albums.length ? "albums" : "albums · no data"))),
    el("fieldset", {}, el("legend", {}, "Top lists"),
      rankings.map(({ name, input, number }) => el("div", { class: "ranking-option" }, el("label", {}, input, "Top"), number,
        el("span", {}, input.disabled ? name + " · no data" : name))),
      el("p", { class: "muted" }, "Choose 1 to " + maxTop + " for each list.")),
    online, artistImages.panel, custom.panel, picker.panel, save, message),
    canvas));
  container.append(dialog);
  dialog.showModal();
  redraw();
  if (!logo.naturalWidth) logoReady.then(() => { if (dialog.open) redraw(); });

  function redraw() {
    const highlights = selected.filter(({ input }) => input.checked);
    const activeRankings = rankings.filter(({ input }) => input.checked);
    const entries = [...highlights, ...rankingEntries(activeRankings)];
    online.hidden = !grid.checked && !entries.length;
    if (fetched && !load.disabled && entries.some(({ id, item }) => !fetched.has(highlightKey(id, item)))) {
      progress.textContent = "New items were added. Press Fetch artwork again for their pictures.";
    }
    const targets = new Map();
    const customTargets = new Map();
    const artistTargets = new Map();
    const addAlbum = (album) => {
      const key = albumKey(album);
      const label = [album.name, album.artist].filter(Boolean).join(" · ");
      targets.set(key, { key, title: album.name, artist: album.artist, label });
      customTargets.set(key, { key, label: "Album · " + label });
    };
    for (const { id, item, inRanking } of entries) {
      if (id === "game") continue;
      if (id === "movie" || id === "show") {
        const key = highlightKey(id, item);
        customTargets.set(key, { key, label: placeholders[id] + " · " + item.name });
        continue;
      }
      if (id === "artist") {
        const key = artistPhotoKey(item);
        artistTargets.set(key, { key, label: item.name });
        customTargets.set(key, { key, label: "Artist · " + item.name });
      }
      if (id === "artist" && inRanking) continue;
      if (id === "song") {
        const key = highlightKey(id, item);
        const label = [item.name, item.artist].filter(Boolean).join(" · ");
        customTargets.set(key, { key, label: "Song · " + label });
      }
      if (id === "album") addAlbum(item);
      else if (id === "song" && item.cover) addAlbum(item.cover);
      else {
        const key = highlightKey(id, item);
        targets.set(key, { key, title: item.cover?.name, artist: item.artist || (id === "artist" ? item.name : ""),
          label: (id === "artist" ? "Artist · " : "Song · ") + item.name });
      }
    }
    if (grid.checked) gridAlbums().forEach(addAlbum);
    picker.setTargets([...targets.values()]);
    custom.setTargets([...customTargets.values()]);
    artistImages.setTargets([...artistTargets.values()]);
    for (const { id, item } of entries) {
      if (id !== "game" || !item.fromGameLobby) continue;
      const key = highlightKey(id, item);
      if (!localGames.has(key)) localGames.set(key, loadLocalGame(item));
    }
    for (const { id, item, inRanking } of entries) {
      // A song uses its own track's cover whatever album it was captured under;
      // an album only accepts a cover captured under that album's title.
      if (id === "song") {
        requestLocal(highlightKey(id, item), item.trackIds);
        if (item.cover) requestAlbumLocal(item.cover);
      } else if (id === "album") requestAlbumLocal(item);
      else if (id === "artist" && item.cover) requestAlbumLocal(item.cover);
    }
    if (grid.checked) gridAlbums().forEach(requestAlbumLocal);
    paint(canvas, { mode, title, cells, offset: start.getDay(), size: size.value },
      highlights, activeRankings, grid.checked ? gridAlbums() : [], covers, custom.images);
  }

  function requestAlbumLocal(album) {
    const key = albumKey(album);
    requestLocal(key, ranks.albumTracks.get(key), album.name);
  }

  // albumName is set for album covers: the cover must have been captured under that title.
  function requestLocal(key, ids, albumName = null) {
    if (localUnavailable || !ids?.length || localTried.has(key) || custom.images.get(key)) return;
    localTried.add(key);
    const job = new Promise((resolve) => localQueue.push({ key, ids, albumName, resolve }));
    pendingLocal.add(job);
    job.then(() => pendingLocal.delete(job));
    pumpLocal();
  }

  function pumpLocal() {
    while (localRunning < 3 && localQueue.length) {
      const job = localQueue.shift();
      localRunning++;
      findLocal(job).catch(() => {}).finally(() => {
        localRunning--;
        job.resolve();
        pumpLocal();
      });
    }
  }

  async function findLocal({ key, ids, albumName }) {
    let failed = false;
    for (const id of ids.slice(0, 5)) {
      if (!dialog.open || localUnavailable) return;
      if (!localById.has(id)) localById.set(id, localImage(id));
      const found = await localById.get(id);
      if (!dialog.open) return;
      if (found?.failed) {
        failed = true;
        continue;
      }
      if (!found) continue;
      if (albumName !== null) {
        const wanted = normalize(albumName);
        if (!wanted || !found.album || normalize(found.album) !== wanted) continue;
      }
      covers.local.set(key, found.image);
      redraw();
      return;
    }
    // A transient failure may be retried by a later redraw.
    if (failed) localTried.delete(key);
  }

  const unsupportedCodes = ["engine_not_running", "engine_not_found", "protocol_mismatch", "untrusted_engine"];
  let localFailures = 0;

  async function localImage(id) {
    let cover;
    try {
      cover = await api.songCover(id);
      localFailures = 0;
    } catch (error) {
      localById.delete(id); // Failures are never cached as "no cover".
      // No code at all is what an engine or dashboard without the command gives; stop asking.
      // Anything else (busy, timeout) may pass, so only give up after repeated failures.
      if (!error?.code || unsupportedCodes.includes(error.code) || ++localFailures >= 3) localUnavailable = true;
      return { failed: true };
    }
    if (cover?.exportable !== true || !cover.data_uri?.startsWith("data:image/") || !dialog.open) return null;
    try {
      const image = new Image();
      image.src = cover.data_uri;
      await image.decode();
      return { image, album: typeof cover.album === "string" ? cover.album : "" };
    } catch {
      return null;
    }
  }
  function rankingEntries(activeRankings) {
    return activeRankings.flatMap(({ id, items, input }) => items.map((item) => ({ id, item, input, inRanking: true })));
  }

  async function remember(key, url, saved = false) {
    if (!url || !dialog.open) return;
    const image = new Image();
    image.src = url;
    await image.decode();
    if (picked.has(key)) return covers.picked.get(key);
    // A release the user saved earlier outranks local and online covers.
    if (saved && dialog.open) {
      picked.add(key);
      covers.picked.set(key, image);
    } else covers.online.set(key, image);
    if (dialog.open) redraw();
    return image;
  }

  async function loadLocalGame(game) {
    try {
      const search = Array.from(game.name).slice(0, 100).join("");
      const page = await api.games({ search, limit: 500, offset: 0 });
      const entry = page.items.find((row) => row.subject_id === game.subjectId);
      if (entry && dialog.open) await remember(highlightKey("game", game), await api.gameLobbyCover(entry.canonical_key));
    } catch {
      // A missing local cover can be looked up on request.
    }
  }

  async function albumImage(album) {
    if (!album || !dialog.open) return;
    const key = albumKey(album);
    const cover = albumCover(covers, custom.images, album);
    const releaseId = savedRelease(key);
    if (cover && !(releaseId && !custom.images.get(key) && !covers.picked.get(key))) return cover;
    if (!releaseId && !album.artist) return cover;
    return (await remember(key, await api.calendarAlbumCover(album.name, album.artist || "", null, releaseId), !!releaseId)) || cover;
  }

  async function highlightImage(id, item, input, inRanking) {
    if (id === "album") return albumImage(item);
    const key = highlightKey(id, item);
    if (id === "game") await localGames.get(key);
    const releaseId = inRanking && id === "artist" ? null : savedRelease(key);
    const cover = id === "artist" && releaseId ? covers.get(key) : coverFor(covers, custom.images, id, item, inRanking);
    const overridable = releaseId && !custom.images.get(key) && !covers.picked.get(key);
    if ((cover && !overridable) || !dialog.open || !input.checked) return cover;
    if (releaseId) return (await remember(key, await api.calendarAlbumCover(null, "", null, releaseId), true)) || cover;
    if (cover) return cover;
    if (id === "artist") return; // Photos were asked for together, in loadArtistPhotos.
    if (id !== "song") return remember(key, await api.calendarHighlightArt(id, item.name));
    const album = await albumImage(item.cover);
    if (!album && item.artist && dialog.open && input.checked) {
      return remember(key, await api.calendarAlbumCover(null, item.artist, item.name));
    }
    return album;
  }

  // All artists of the export in one go: asking one by one gets refused.
  async function loadArtistPhotos(jobs) {
    const names = new Map();
    for (const { id, item, input } of jobs) {
      if (id === "artist" && input.checked && !covers.get(artistPhotoKey(item)) && !custom.images.get(artistPhotoKey(item))) names.set(item.name.trim(), item);
    }
    if (!names.size) return false;
    progress.textContent = "Looking for " + (names.size === 1 ? "an artist photo…" : names.size + " artist photos…");
    const waiting = [...names.keys()];
    let busy = false;
    // In groups of ten, so closing the export stops the rest.
    while (waiting.length && dialog.open) {
      const result = await api.calendarArtistPhotos(waiting.splice(0, 10));
      busy ||= result.busy;
      for (const [name, url] of Object.entries(result.photos)) {
        const item = names.get(name);
        if (item) await remember(artistPhotoKey(item), url).catch(() => {});
      }
    }
    return busy;
  }

  async function loadArtwork() {
    load.disabled = true;
    save.disabled = true;
    try {
      await Promise.all([custom.ready(), ...pendingLocal]);
      if (!dialog.open) return;
      const jobs = selected.filter(({ input }) => input.checked);
      jobs.push(...rankingEntries(rankings.filter(({ input }) => input.checked)));
      if (grid.checked) jobs.push(...gridAlbums().map((item) => ({ id: "album", item, input: grid })));
      fetched = new Set([...(fetched || []), ...jobs.map(({ id, item }) => highlightKey(id, item))]);
      const busy = await loadArtistPhotos(jobs).catch(() => true);
      let found = 0;
      let finished = 0;
      const attempts = new Map();
      for (const { id, item, input, inRanking } of jobs) {
        if (!dialog.open) break;
        finished++;
        if (!input.checked) continue;
        progress.textContent = "Checking " + finished + " of " + jobs.length + " artworks…";
        try {
          const key = id === "artist" && (inRanking || !savedRelease(highlightKey(id, item)))
            ? artistPhotoKey(item) : highlightKey(id, item);
          if (!attempts.has(key)) attempts.set(key, highlightImage(id, item, input, inRanking));
          const image = await attempts.get(key);
          const fallback = !image && id === "artist" && input.checked && await albumImage(item.cover);
          if (image || fallback) found++;
        } catch {
          // Leave the labeled tile when the catalog has no usable image.
        }
      }
      progress.textContent = found + " of " + jobs.length + " artwork slots filled."
        + (busy ? " The photo services did not answer for some artists. Try again in a minute." : "");
    } catch (error) {
      progress.textContent = describeError(error).text;
    } finally {
      load.disabled = false;
      save.disabled = false;
    }
  }
  async function saveImage() {
    save.disabled = true;
    try {
      const games = [...selected, ...rankingEntries(rankings)].filter(({ id, input }) => id === "game" && input.checked);
      await Promise.all([custom.ready(), logoReady, ...pendingLocal, ...games.map(({ item }) => localGames.get(highlightKey("game", item)))]);
      if (!dialog.open) return;
      const png = canvas.toDataURL("image/png").split(",")[1];
      const suffix = size.value === "auto" ? "" : "-" + size.value;
      const saved = await api.saveCalendarPng("2LogIt-" + period + "-" + dateKey(start) + suffix + ".png", png);
      if (saved) message.textContent = "PNG saved.";
    } catch (error) {
      message.textContent = describeError(error).text;
    } finally {
      save.disabled = false;
    }
  }
}
