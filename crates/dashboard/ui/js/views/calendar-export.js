import { el, labeled, select } from "../dom.js";
import { api, describeError } from "../api.js";
import { formatDuration } from "../format.js";
import { calendarActivity, dateKey, dayFill, groupedActivity, heatLevel, mergeIntervals } from "./activity-data.js";
import { musicBrainzPicker, savedRelease } from "./musicbrainz-picker.js";
import { customCoverPicker } from "./custom-cover-picker.js";

const weekdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const ink = "#f4f5f7";
const muted = "#a9adb6";
const amber = "#f5a623";
const margin = 56;
const exportSizes = {
  auto: { label: "Fit content", width: 1080 },
  phone: { label: "Phone (9:16)", width: 1080, height: 1920 },
  post: { label: "Post (4:5)", width: 1080, height: 1350 },
  wide: { label: "Wide (16:9)", width: 1920, height: 1080 },
};
const normalize = (value) => value.trim().normalize().toLowerCase();
const albumKey = ({ name, artist }) => JSON.stringify(["album", normalize(name), normalize(artist || "")]);
const highlightKey = (id, item) => id === "album" ? albumKey(item)
  : id === "game" ? JSON.stringify([id, item.subjectId ?? normalize(item.name)])
  : JSON.stringify([id, normalize(item.name), normalize(item.artist || "")]);
const placeholders = { song: "Track", artist: "Artist", album: "Album", game: "Game" };
const artistPhotoKey = (item) => JSON.stringify(["artist-photo", normalize(item.name)]);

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
  if (id === "artist" && inRanking) return covers.get(artistPhotoKey(item));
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

function playedTime(ms) {
  const minutes = Math.floor(ms / 60000);
  if (!minutes) return "Less than 1m played";
  const hours = Math.floor(minutes / 60);
  return (hours ? hours + "h " : "") + minutes % 60 + "m played";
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
  const top = {
    song: rank(songs, (span) => ({ name: span.track, artist: span.artist, cover: coverOf(span) })).slice(0, 5),
    artist: rank(songs, (span) => ({ name: span.artist, cover: coverOf(span) })).slice(0, 5),
    game: rank(games, (span, group) => ({
      name: span.effective_subject_name, subjectId: span.effective_subject_id, fromGameLobby: group.fromGameLobby,
    })).slice(0, 5),
  };
  return {
    song: top.song[0],
    artist: top.artist[0],
    album: albums[0],
    game: top.game[0],
    albums: albums.slice(0, 25),
    albumTracks,
    top,
  };
}

function artworkTile(ctx, image, label, x, y, tileWidth, tileHeight = tileWidth) {
  ctx.fillStyle = "#202631";
  ctx.fillRect(x, y, tileWidth, tileHeight);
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
  ctx.font = (bold ? "600 " : "") + size + "px Inter, Segoe UI, sans-serif";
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
      ctx.fillStyle = colors[heatLevel(ms)];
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
      ctx.fillStyle = colors[heatLevel(ms)];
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
    ctx.fillStyle = colors[heatLevel(ms)];
    ctx.fillRect(x, row + 46 - fill, step - 6, fill);
    ctx.fillStyle = "#141922";
    ctx.fillRect(x + 8, row + 7, 34, 30);
    text(ctx, String(date.getDate()), x + 13, row + 10, 22, ink, true);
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
  const columnCount = wide ? 8 : albums.length > 16 ? 5 : albums.length > 9 ? 4 : 3;
  const gap = 12;
  const tile = Math.floor((inside - (columnCount - 1) * gap) / columnCount);
  const albumRow = tile + 72;
  const highlightRow = 156;
  const game = highlights.find(({ id }) => id === "game");
  const music = highlights.filter(({ id }) => id !== "game");
  const coverHeight = 228;
  const gameRow = coverHeight + 24 + gap;
  const musicColumns = wide ? 3 : 2;
  const rankingHeader = 48;
  const rankingRow = (id) => id === "game" ? 152 : 100;
  const rankingHeight = ({ id, items }) => rankingHeader + rankingRow(id) * items.length + gap;
  const rankingsHeight = wide ? Math.max(0, ...rankings.map(rankingHeight))
    : rankings.reduce((sum, ranking) => sum + rankingHeight(ranking), 0);
  const contentHeight = Math.ceil(chartBottom + 124 + Math.ceil(music.length / musicColumns) * highlightRow
    + (game ? gameRow : 0) + rankingsHeight
    + (albums.length ? 54 + Math.ceil(albums.length / columnCount) * albumRow : 0));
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
  if (mode !== "Year") text(ctx, "Full bar = 24 hours", margin + 255, y, 17, muted);
  y += 44;

  const card = (inside - (musicColumns - 1) * gap) / musicColumns;
  music.forEach(({ id, label, item }, i) => {
    const x = margin + i % musicColumns * (card + gap);
    const top = y + Math.floor(i / musicColumns) * highlightRow;
    ctx.fillStyle = "#141922";
    ctx.fillRect(x, top, card, highlightRow - gap);
    const album = id === "artist" && item.cover ? albumCover(covers, custom, item.cover) : null;
    artworkTile(ctx, coverFor(covers, custom, id, item) || album, placeholders[id], x + 12, top + 12, 120);
    const textX = x + 148;
    text(ctx, label, textX, top + 25, 17, amber);
    text(ctx, item.name, textX, top + 53, 24, ink, true, card - 164);
    const info = [item.artist, formatDuration(item.duration)].filter(Boolean).join(" · ");
    text(ctx, info, textX, top + 88, 18, muted, false, card - 164);
  });
  y += Math.ceil(music.length / musicColumns) * highlightRow;

  if (game) {
    const cover = covers.get(highlightKey("game", game.item));
    const coverWidth = cover ? Math.min(440, coverHeight * cover.naturalWidth / cover.naturalHeight) : 152;
    ctx.fillStyle = "#141922";
    ctx.fillRect(margin, y, inside, gameRow - gap);
    artworkTile(ctx, cover, placeholders.game, margin + 12, y + 12, coverWidth, coverHeight);
    const textX = margin + coverWidth + 36;
    const textWidth = margin + inside - textX - 24;
    text(ctx, game.label, textX, y + 76, 18, amber);
    text(ctx, game.item.name, textX, y + 106, 28, ink, true, textWidth);
    text(ctx, playedTime(game.item.duration), textX, y + 148, 20, muted);
    y += gameRow;
  }

  const rankingWidth = wide ? (inside - gap * (rankings.length - 1)) / Math.max(1, rankings.length) : inside;
  let rankingY = y;
  for (const [column, { id, label, items }] of rankings.entries()) {
    const x = wide ? margin + column * (rankingWidth + gap) : margin;
    const rowHeight = rankingRow(id);
    const timeX = x + rankingWidth - 108;
    text(ctx, label, x + 18, rankingY + 13, 25, ink, true);
    text(ctx, "Time spent", timeX, rankingY + 18, 17, muted);
    for (const [index, item] of items.entries()) {
      const rowY = rankingY + rankingHeader + index * rowHeight;
      const middle = rowY + rowHeight / 2;
      ctx.fillStyle = "rgba(245, 166, 35, 0.28)";
      ctx.fillRect(x + 18, rowY, rankingWidth - 36, 1);
      text(ctx, String(index + 1), x + 18, middle - 11, 19, amber, true);
      const cover = coverFor(covers, custom, id, item, true);
      const ratio = cover ? cover.naturalWidth / cover.naturalHeight : id === "game" ? 2 / 3 : 1;
      const posterWidth = Math.min(id === "game" ? 148 : 84, (rowHeight - 16) * ratio);
      const posterHeight = Math.min(rowHeight - 16, posterWidth / ratio);
      if (cover) ctx.drawImage(cover, x + 48, middle - posterHeight / 2, posterWidth, posterHeight);
      const nameX = x + 66 + (id === "game" ? posterWidth : 84);
      const nameWidth = timeX - nameX - 14;
      text(ctx, item.name, nameX, middle - (item.artist ? 25 : 12), 22, ink, true, nameWidth);
      if (item.artist) text(ctx, item.artist, nameX, middle + 5, 17, muted, false, nameWidth);
      text(ctx, formatDuration(item.duration), timeX, middle - 12, 20, ink);
    }
    if (!wide) rankingY += rankingHeight({ id, items });
  }
  y += rankingsHeight;

  if (albums.length) {
    text(ctx, "Album grid", margin, y, 28, ink, true);
    y += 44;
    albums.forEach((album, i) => {
      const x = margin + i % columnCount * (tile + gap);
      const top = y + Math.floor(i / columnCount) * albumRow;
      artworkTile(ctx, albumCover(covers, custom, album), "Cover unavailable", x, top, tile);
      ctx.fillStyle = "#141922";
      ctx.fillRect(x, top + tile, tile, 60);
      text(ctx, album.name, x + 10, top + tile + 9, 19, ink, true, tile - 20);
      text(ctx, album.artist, x + 10, top + tile + 34, 16, muted, false, tile - 20);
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
  const options = Object.entries({ song: "Song", artist: "Artist", album: "Album", game: "Game" }).map(([id, name]) => {
    const label = name + " of the " + period;
    const input = el("input", { type: "checkbox", disabled: !ranks[id], onchange: redraw });
    selected.push({ id, label, item: ranks[id], input });
    return el("label", {}, input, ranks[id] ? label : label + " · no data");
  });
  const rankings = Object.entries({ game: "Top 5 games", song: "Top 5 songs", artist: "Top 5 artists" }).map(([id, label]) => {
    const items = ranks.top[id];
    const input = el("input", { type: "checkbox", disabled: !items.length, onchange: redraw });
    return { id, label, items, input };
  });
  const grid = el("input", { type: "checkbox", disabled: !ranks.albums.length, onchange: redraw });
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
  const localGames = new Map();
  const load = el("button", { type: "button", onclick: loadArtwork }, "Fetch artwork");
  online.append(el("p", { class: "muted" }, "Sends track, artist, album and game names from the selected parts of the export to MusicBrainz, Wikidata or Steam as needed."), load, progress);
  const save = el("button", { type: "button", class: "primary", onclick: saveImage }, "Save PNG");
  const dialog = el("dialog", { class: "calendar-export-dialog", "aria-labelledby": "calendar-export-title",
    onclose: () => dialog.remove() },
  el("div", { class: "section-heading" }, el("h2", { id: "calendar-export-title" }, "Export " + period),
    el("button", { type: "button", onclick: () => dialog.close(), autofocus: true }, "Close")),
  el("div", { class: "calendar-export-layout" },
    el("div", { class: "calendar-export-options" }, el("fieldset", {},
      el("legend", {}, "Format"), labeled("Image size", size)),
    el("fieldset", {}, el("legend", {}, "Include in image"),
      options, el("label", {}, grid, ranks.albums.length ? "Album grid" : "Album grid · no data")),
    el("fieldset", {}, el("legend", {}, "Rankings by time spent"),
      rankings.map(({ label, input, items }) => el("label", {}, input, items.length ? label : label + " · no data"))),
    custom.panel, online, picker.panel, save, message),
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
    const targets = new Map();
    const customTargets = new Map();
    const addAlbum = (album) => {
      const key = albumKey(album);
      const label = [album.name, album.artist].filter(Boolean).join(" · ");
      targets.set(key, { key, title: album.name, artist: album.artist, label });
      customTargets.set(key, { key, label: "Album · " + label });
    };
    for (const { id, item, inRanking } of entries) {
      if (id === "game") continue;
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
    if (grid.checked) ranks.albums.forEach(addAlbum);
    picker.setTargets([...targets.values()]);
    custom.setTargets([...customTargets.values()]);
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
      else if (id === "artist" && !inRanking && item.cover) requestAlbumLocal(item.cover);
    }
    if (grid.checked) ranks.albums.forEach(requestAlbumLocal);
    paint(canvas, { mode, title, cells, offset: start.getDay(), size: size.value },
      highlights, activeRankings, grid.checked ? ranks.albums : [], covers, custom.images);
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
    if (id === "artist") return remember(artistPhotoKey(item), await api.calendarHighlightArt(id, item.name));
    if (id !== "song") return remember(key, await api.calendarHighlightArt(id, item.name));
    const album = await albumImage(item.cover);
    if (!album && item.artist && dialog.open && input.checked) {
      return remember(key, await api.calendarAlbumCover(null, item.artist, item.name));
    }
    return album;
  }

  async function loadArtwork() {
    load.disabled = true;
    save.disabled = true;
    try {
      await Promise.all([custom.ready(), ...pendingLocal]);
      if (!dialog.open) return;
      const jobs = selected.filter(({ input }) => input.checked);
      jobs.push(...rankingEntries(rankings.filter(({ input }) => input.checked)));
      if (grid.checked) jobs.push(...ranks.albums.map((item) => ({ id: "album", item, input: grid })));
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
          const fallback = !image && id === "artist" && !inRanking && input.checked && await albumImage(item.cover);
          if (image || fallback) found++;
        } catch {
          // Leave the labeled tile when the catalog has no usable image.
        }
      }
      progress.textContent = found + " of " + jobs.length + " artwork slots filled.";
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
