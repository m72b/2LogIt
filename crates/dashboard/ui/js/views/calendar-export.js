import { el, labeled, select } from "../dom.js";
import { api, describeError } from "../api.js";
import { formatDuration } from "../format.js";
import { dateKey, dayFill, dayLevel } from "./activity-data.js";
import { musicBrainzPicker } from "./musicbrainz-picker.js";
import { customCoverPicker } from "./custom-cover-picker.js";
import { artistImagePicker } from "./artist-image-picker.js";
import { exportCovers } from "./export-covers.js";
import { albumCover, amber, artworkTile, coverFor, heatColors, ink, logo, logoReady, muted, rule, text } from "./export-paint.js";
import {
  albumKey, artistPhotoKey, calendarHighlights, episodeText, hasPoster, highlightKey, maxAlbums, maxTop,
  pickedItem, placeholders, posterInfo, saveChoices, savePick, savedChoices,
} from "./highlights.js";

const weekdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const margin = 56;
const topStorageKey = "2logit.calendar-export.top";
const exportSizes = {
  auto: { label: "Fit content", width: 1080 },
  phone: { label: "Phone (9:16)", width: 1080, height: 1920 },
  post: { label: "Post (4:5)", width: 1080, height: 1350 },
  wide: { label: "Wide (16:9)", width: 1920, height: 1080 },
};

function topCount(value, max = maxTop) {
  const count = Math.round(Number(value));
  return Number.isFinite(count) && count >= 1 ? Math.min(count, max) : null;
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
  const colors = heatColors(canvas);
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

export function openCalendarExport(container, { mode, start, end, title, spans, days, onclosed = () => {} }) {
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
    const idOf = (item) => String(item.subjectId ?? item.name);
    const choice = select(watched.map((item) => [idOf(item), item.episodes ? item.name + " · " + episodeText(item.episodes) : item.name]), idOf(entry.item));
    choice.setAttribute("aria-label", entry.label);
    entry.item = pickedItem(entry.id, period, start, watched);
    choice.value = idOf(entry.item);
    choice.addEventListener("change", () => {
      entry.item = watched.find((item) => idOf(item) === choice.value) || watched[0];
      savePick(entry.id, period, start, entry.item);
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
  const picker = musicBrainzPicker((key, image) => art.pick(key, image));
  const custom = customCoverPicker(() => {
    if (dialog.open) redraw();
  });
  const artistImages = artistImagePicker({
    choices: (name) => api.calendarArtistChoices(name),
    save: (key, url) => custom.choose(key, url),
    chosen: (key) => custom.images.get(key),
  });
  const art = exportCovers({ custom, isOpen: () => dialog.open && dialog.isConnected, changed: redraw, albumTracks: ranks.albumTracks });
  let fetched = null; // Keys of the items the last lookup covered.
  const load = el("button", { type: "button", onclick: loadArtwork }, "Fetch artwork");
  online.append(el("p", { class: "muted" }, "Sends track, artist, album, game, movie and show names from the selected parts of the export to MusicBrainz, Apple, Deezer, Wikipedia, Wikidata, Steam or Stremio's catalog as needed."), load, progress);
  const save = el("button", { type: "button", class: "primary", onclick: saveImage }, "Save PNG");
  const dialog = el("dialog", { class: "calendar-export-dialog", "aria-labelledby": "calendar-export-title",
    onclose: () => {
      dialog.remove();
      onclosed();
    } },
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
    entries.forEach(art.request);
    if (grid.checked) gridAlbums().forEach((item) => art.request({ id: "album", item }));
    paint(canvas, { mode, title, cells, offset: start.getDay(), size: size.value },
      highlights, activeRankings, grid.checked ? gridAlbums() : [], art.covers, custom.images);
  }

  function rankingEntries(activeRankings) {
    return activeRankings.flatMap(({ id, items, input }) => items.map((item) => ({ id, item, input, inRanking: true })));
  }

  async function loadArtwork() {
    load.disabled = true;
    save.disabled = true;
    try {
      const jobs = [
        ...selected.filter(({ input }) => input.checked),
        ...rankingEntries(rankings.filter(({ input }) => input.checked)),
        ...(grid.checked ? gridAlbums().map((item) => ({ id: "album", item, input: grid })) : []),
      ].map(({ id, item, input, inRanking }) => ({ id, item, inRanking, wanted: () => input.checked }));
      fetched = new Set([...(fetched || []), ...jobs.map(({ id, item }) => highlightKey(id, item))]);
      await art.fetch(jobs, (message) => { progress.textContent = message; });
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
      await Promise.all([art.ready(), logoReady]);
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
