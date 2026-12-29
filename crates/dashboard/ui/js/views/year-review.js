// The year in review: up to nine pictures of one year, opened from the Calendar.
// It only reads the history; covers are looked up online when the user asks.
import { el } from "../dom.js";
import { api, describeError } from "../api.js";
import { mergeIntervals } from "./activity-data.js";
import { customCoverPicker } from "./custom-cover-picker.js";
import { exportCovers } from "./export-covers.js";
import { albumCover, amber, coverFor, heatColors, ink, logo, logoReady, text } from "./export-paint.js";
import {
  albumKey, artistPhotoKey, calendarHighlights, highlightKey, pickedItem, placeholders, saveChoices, savedChoices, savePick,
} from "./highlights.js";
import { pictureEditor } from "./picture-editor.js";
import { buildPages, firstPlays, height, inside, margin, sum, width, yearRecords } from "./year-review-pages.js";

// Which music lists are shown, how long they are, and the user's own order of artists,
// songs and movies per year.
const listStorageKey = "2logit.year-review.music";
const maxEntries = 10;
const maxChoices = 200;
const listNames = { artist: "artists", song: "songs", movie: "movies" };
const movieCount = 5;
// The key of an entry's own picture.
const pictureKey = (id, item) => id === "artist" ? artistPhotoKey(item) : highlightKey(id, item);

// The user's entries first (those that still exist), then the most played ones.
function arranged(ranked, id, order) {
  const byKey = new Map(ranked.map((item) => [highlightKey(id, item), item]));
  const chosen = new Set(order.map((key) => byKey.get(key)).filter(Boolean));
  return [...chosen, ...ranked.filter((item) => !chosen.has(item))];
}

const validCount = (value) => {
  const wanted = Math.round(Number(value));
  return value !== "" && Number.isFinite(wanted) && wanted >= 1 ? Math.min(maxEntries, wanted) : null;
};

/** Opens the review; resolves to false when the year has nothing to show. */
export async function openYearReview(container, { start, end, spans, days, stillWanted = () => true, onclosed = () => {} }) {
  // Without the first plays there is just no "New this year" page.
  const firsts = await firstPlays().catch(() => null);
  if (!stillWanted()) return true;
  const ranks = calendarHighlights(spans, start, end);
  const records = yearRecords(days, start, end);
  const time = (groups) => sum(mergeIntervals(groups.flatMap((group) => group.intervals)));
  const year = String(start.getFullYear());
  const saved = savedChoices(listStorageKey);
  const orderOf = (id) => Array.isArray(saved.order?.[year]?.[id]) ? saved.order[year][id] : [];
  // The movie of the year is the one picked in the Calendar's export, wherever it was changed.
  const inOrder = (id, order) => {
    const items = arranged(ranks.ranked[id], id, order);
    const pick = id === "movie" && pickedItem("movie", "year", start, items);
    return pick ? [pick, ...items.filter((item) => item !== pick)] : items;
  };
  const lists = Object.fromEntries(Object.keys(listNames).map((id) => {
    const order = orderOf(id);
    const fixed = id === "movie";
    return [id, { on: fixed || saved[id]?.on !== false, count: fixed ? movieCount : validCount(saved[id]?.count ?? "") ?? 5, order, items: inOrder(id, order) }];
  }));
  if (!lists.artist.on && !lists.song.on) lists.artist.on = lists.song.on = true;
  const build = () => buildPages({
    start, end, days, ranks, firsts, records, lists,
    times: { game: time(ranks.groups.game), music: time(ranks.groups.music), video: time(ranks.groups.video) },
  });
  let pages = build();
  if (!pages.length) return false;

  const yearLabel = Date.now() < +end ? year + " so far" : year;
  let current = 0;
  const custom = customCoverPicker(() => redraw());
  const art = exportCovers({ custom, isOpen: () => dialog.open && dialog.isConnected, changed: redraw, albumTracks: ranks.albumTracks });
  const showing = (id, item) => id === "album" ? albumCover(art.covers, custom.images, item)
    : coverFor(art.covers, custom.images, id, item, id === "artist");
  const picture = pictureEditor({ cover: showing, own: (key) => Boolean(custom.images.get(key)), save: (key, url) => custom.choose(key, url) });
  const allEntries = () => [...new Map(pages.flatMap((page) => page.entries).map((item) => [highlightKey(item.id, item.item), item])).values()];
  let entries = allEntries();

  const canvas = el("canvas", { width, height, role: "img" });
  const status = el("p", { class: "muted", role: "status" });
  const previous = el("button", { type: "button", "aria-label": "Previous page", onclick: () => go(current - 1) }, "‹");
  const next = el("button", { type: "button", "aria-label": "Next page", autofocus: true, onclick: () => go(current + 1) }, "›");
  const position = el("p", { class: "year-review-position", "aria-live": "polite" });
  const load = el("button", { type: "button", onclick: loadArtwork }, "Fetch artwork");
  const save = el("button", { type: "button", class: "primary", onclick: saveImage }, "Save picture");
  const order = listEditor();
  const hint = el("p", { class: "muted" }, "Click a picture on the page to change it.");
  const layer = el("div", { class: "year-review-layer" });
  const frame = el("div", { class: "year-review-frame" }, canvas, layer);
  let editing = false;
  let selected = null; // The key of the chosen picture.
  let spots = []; // Where the pictures of this page are.
  let spotsDrawn = "";
  const edit = el("button", { type: "button", "aria-expanded": "false", "aria-controls": "year-review-editor", onclick: () => {
    editing = !editing;
    if (!editing) selected = null;
    showEditor();
  } }, "Edit page");
  const editor = el("aside", { id: "year-review-editor", class: "year-review-editor calendar-export-options", "aria-label": "Edit page", hidden: true },
    hint, picture.panel, order.panel);
  const dialog = el("dialog", { class: "year-review", "aria-labelledby": "year-review-title", onclose: () => {
    window.removeEventListener("pointerup", swipeEnd);
    window.removeEventListener("pointercancel", cancelSwipe);
    dialog.remove();
    onclosed();
  }, onkeydown: (event) => {
    // The arrow keys belong to the fields of the editor while one is used.
    if (event.target.closest("input, select, textarea")) return;
    const target = { ArrowLeft: current - 1, ArrowRight: current + 1, Home: 0, End: pages.length - 1 }[event.key];
    if (target === undefined) return;
    event.preventDefault();
    go(target);
  } },
  el("div", { class: "section-heading" }, el("h2", { id: "year-review-title" }, "Year in review"), position,
    el("button", { type: "button", onclick: () => dialog.close() }, "Close")),
  el("div", { class: "year-review-main" }, el("div", { class: "year-review-stage" }, previous, frame, next), editor),
  el("div", { class: "year-review-actions" }, edit, entries.length ? load : null, save, status),
  entries.length ? el("p", { class: "muted year-review-note" }, "Fetch artwork sends the track, artist, album, game, movie and show names on these pages to MusicBrainz, Apple, Deezer, Wikipedia, Wikidata, Steam or Stremio's catalog as needed.") : null);

  // Swipe with a finger, pen or mouse.
  let swipe = null;
  let swiped = false;
  frame.addEventListener("pointerdown", (event) => {
    swipe = event.clientX;
    swiped = false;
  });
  window.addEventListener("pointerup", swipeEnd);
  window.addEventListener("pointercancel", cancelSwipe);
  function swipeEnd(event) {
    const moved = swipe === null ? 0 : event.clientX - swipe;
    swipe = null;
    if (Math.abs(moved) <= 50) return;
    swiped = true; // The click that follows does not choose a picture.
    setTimeout(() => { swiped = false; });
    go(current + (moved < 0 ? 1 : -1));
  }
  function cancelSwipe() {
    swipe = null;
  }

  container.append(dialog);
  dialog.showModal();
  loadCovers();
  go(0);
  if (!logo.naturalWidth) logoReady.then(redraw);
  return true;

  // The covers on this PC, also the user's own, for every page.
  function loadCovers() {
    const keys = new Set(entries.flatMap(({ id, item }) => [pictureKey(id, item), ...(id === "song" && item.cover ? [albumKey(item.cover)] : [])]));
    custom.setTargets([...keys].map((key) => ({ key, label: "" })));
    entries.forEach(art.request);
  }

  function showEditor() {
    const { name, entries: shown } = pages[current];
    const chosen = shown.find(({ id, item }) => pictureKey(id, item) === selected);
    if (!chosen) selected = null;
    edit.hidden = !shown.length;
    edit.setAttribute("aria-expanded", String(editing));
    editor.hidden = !editing || !shown.length;
    hint.hidden = Boolean(chosen);
    picture.show(chosen ? { ...chosen, key: selected } : null);
    order.show(name);
    for (const button of layer.children) button.setAttribute("aria-pressed", String(button.dataset.key === selected));
  }

  function choose(key) {
    if (swiped) {
      swiped = false;
      return;
    }
    editing = true;
    selected = key;
    showEditor();
    editor.scrollTop = 0;
  }

  // Every picture of the page is a button above the drawing, so the highlight never
  // gets into a saved picture.
  function drawSpots() {
    const drawn = JSON.stringify([current, spots.map(({ key, x, y, w, h }) => [key, x, y, w, h])]);
    if (drawn === spotsDrawn) return;
    spotsDrawn = drawn;
    layer.replaceChildren(...spots.map(({ id, item, key, x, y, w, h }) => {
      const button = el("button", { type: "button", "aria-label": "Change the picture of " + item.name + " (" + placeholders[id].toLowerCase() + ")",
        "aria-pressed": String(key === selected), onclick: () => choose(key) });
      button.dataset.key = key;
      Object.assign(button.style, { left: x / width * 100 + "%", top: y / height * 100 + "%", width: w / width * 100 + "%", height: h / height * 100 + "%" });
      return button;
    }));
  }

  // Music lists on or off, their length, and which artist, song or movie stands where.
  function listEditor() {
    const sections = Object.entries(listNames).filter(([id]) => lists[id].items.length).map(([id, name]) => {
      const list = lists[id];
      const movies = id === "movie";
      const options = ranks.ranked[id].slice(0, maxChoices);
      const on = el("input", { type: "checkbox", checked: list.on, onchange: () => {
        list.on = on.checked;
        changed();
      } });
      const size = el("input", { type: "number", min: 1, max: maxEntries, step: 1, value: list.count, "aria-label": "Number of " + name, oninput: () => {
        const wanted = validCount(size.value);
        if (!wanted || wanted === list.count) return;
        list.count = wanted;
        list.on = on.checked = true;
        changed();
      }, onchange: () => { size.value = list.count; } });
      const places = el("div", { class: "year-review-places" });
      const reset = el("button", { type: "button", onclick: () => {
        list.order = [];
        if (movies) savePick("movie", "year", start, ranks.ranked.movie[0]);
        changed();
        places.querySelector("select")?.focus();
      } }, movies ? "Use most watched" : "Use most played");
      const place = (index) => {
        const choice = el("select", { "aria-label": name + ", place " + (index + 1), onchange: () => {
          const items = [...list.items];
          const from = items.findIndex((item) => highlightKey(id, item) === choice.value);
          if (from < 0) return;
          [items[index], items[from]] = [items[from], items[index]]; // They swap places.
          list.order = items.slice(0, Math.max(list.count, list.order.length)).map((item) => highlightKey(id, item));
          if (movies) savePick("movie", "year", start, items[0]);
          changed();
        } }, options.map((item) => el("option", { value: highlightKey(id, item) }, [item.name, item.artist].filter(Boolean).join(" · "))));
        return el("label", {}, el("span", {}, index + 1), choice);
      };
      const update = () => {
        list.items = inOrder(id, list.order);
        const length = Math.min(list.count, list.items.length);
        while (places.children.length > length) places.lastChild.remove();
        while (places.children.length < length) places.append(place(places.children.length));
        [...places.querySelectorAll("select")].forEach((choice, i) => { choice.value = highlightKey(id, list.items[i]); });
        reset.hidden = !list.order.length && !(movies && list.items[0] !== ranks.ranked.movie[0]);
      };
      update();
      return { id, on, update, node: el("fieldset", {}, el("legend", {}, name[0].toUpperCase() + name.slice(1)),
        movies ? null : el("div", { class: "ranking-option" }, el("label", {}, on, "Top"), size, el("span", {}, name)),
        el("details", { open: movies }, el("summary", {}, "Choose the " + name + " and their order"), places,
          options.length === maxChoices ? el("p", { class: "muted" }, "The " + maxChoices + " " + (movies ? "most watched" : "most played") + " can be chosen.") : null, reset)) };
    });
    const limit = () => {
      // One list always stays.
      const music = sections.filter(({ id }) => id !== "movie");
      const shown = music.filter(({ on }) => on.checked);
      for (const { on } of music) on.disabled = shown.length === 1 && on.checked;
    };
    limit();
    function changed() {
      sections.forEach(({ update }) => update());
      limit();
      const choices = savedChoices(listStorageKey);
      for (const id of ["artist", "song"]) choices[id] = { on: lists[id].on, count: lists[id].count };
      choices.order = { ...choices.order, [year]: Object.fromEntries(Object.keys(listNames).map((id) => [id, lists[id].order])) };
      saveChoices(listStorageKey, choices);
      const { name } = pages[current];
      pages = build();
      entries = allEntries();
      loadCovers();
      go(Math.max(0, pages.findIndex((page) => page.name === name)));
    }
    return {
      panel: el("div", {}, sections.map(({ node }) => node)),
      show: (page) => {
        for (const { id, node } of sections) node.hidden = page !== (id === "movie" ? "Movies" : "Music");
      },
    };
  }

  function go(page) {
    if (page < 0 || page >= pages.length) return;
    if (page !== current) status.textContent = "";
    current = page;
    const { name, lines } = pages[current];
    position.textContent = name + " · " + (current + 1) + " of " + pages.length;
    canvas.setAttribute("aria-label", [name + ", " + yearLabel, ...lines].join(". "));
    // A focused button that gets disabled would drop the keyboard focus.
    const focused = document.activeElement;
    previous.disabled = current === 0;
    next.disabled = current === pages.length - 1;
    if (focused === previous && previous.disabled) next.focus();
    if (focused === next && next.disabled) previous.focus();
    showEditor();
    redraw();
  }

  function redraw() {
    if (!dialog.open) return;
    const ctx = canvas.getContext("2d");
    ctx.fillStyle = "#050506";
    ctx.fillRect(0, 0, width, height);
    ctx.fillStyle = amber;
    ctx.fillRect(margin, 62, 36, 5);
    text(ctx, yearLabel, margin, 82, 28, amber, true, inside - 240);
    if (logo.naturalWidth) {
      ctx.drawImage(logo, width - margin - 176, 72, 176, 176 * logo.naturalHeight / logo.naturalWidth);
    }
    text(ctx, pages[current].name, margin, 128, 62, ink, true, inside);
    spots = [];
    pages[current].draw(ctx, {
      colors: heatColors(canvas),
      place: (id, item, x, y, w, h) => spots.push({ id, item, key: pictureKey(id, item), x, y, w, h }),
      cover: showing,
      album: (item) => showing("album", item),
    });
    drawSpots();
    picture.update();
  }

  async function loadArtwork() {
    load.disabled = save.disabled = true;
    try {
      await art.fetch(entries.map(({ id, item }) => ({ id, item, inRanking: id === "artist", wanted: () => dialog.open })),
        (message) => { status.textContent = message; });
    } catch (error) {
      status.textContent = describeError(error).text;
    } finally {
      load.disabled = save.disabled = false;
    }
  }

  async function saveImage() {
    save.disabled = load.disabled = true;
    const page = current;
    try {
      await Promise.all([art.ready(), logoReady]);
      if (!dialog.open) return;
      go(page);
      const png = canvas.toDataURL("image/png").split(",")[1];
      const saved = await api.saveCalendarPng("2LogIt-" + year + "-review-" + (page + 1) + ".png", png);
      if (saved) status.textContent = "Picture saved.";
    } catch (error) {
      status.textContent = describeError(error).text;
    } finally {
      save.disabled = load.disabled = false;
    }
  }
}
