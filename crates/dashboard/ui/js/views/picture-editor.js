// Changes the picture of one entry of the year in review: a file, or pictures found
// online on request. Nothing is saved before the preview has been accepted.
import { el, labeled } from "../dom.js";
import { api, describeError } from "../api.js";
import { decodeImage, importCover } from "./custom-cover-picker.js";
import { hasPoster, placeholders } from "./highlights.js";

const longest = 900;
const services = {
  artist: "Deezer and Wikipedia", album: "MusicBrainz", song: "MusicBrainz",
  game: "Steam, Wikidata and Wikimedia", movie: "Stremio's catalog", show: "Stremio's catalog",
};

// The whole picture inside the frame, or the frame filled with a part of it.
// position: which part stays, from 0 (top or left) to 1.
function drawFitted(ctx, image, width, height, fill, position) {
  const { naturalWidth: w, naturalHeight: h } = image;
  const scale = (fill ? Math.max : Math.min)(width / w, height / h);
  const at = fill ? position : 0.5;
  ctx.drawImage(image, (width - w * scale) * at, (height - h * scale) * at, w * scale, h * scale);
}

/**
 * cover(id, item): the picture shown now. own(key): whether it is the user's own.
 * save(key, url): keeps a picture, or removes it with null; resolves to true.
 */
export function pictureEditor({ cover, own, save }) {
  let target = null; // {id, item, key}
  let candidate = null; // A picture that is not saved yet.
  let request = 0;
  let busy = false;

  const kind = el("p", { class: "eyebrow" });
  const name = el("h3", { tabIndex: -1 });
  const preview = el("canvas", { role: "img" });
  const whole = el("input", { type: "radio", name: "picture-fit", checked: true, onchange: update });
  const fill = el("input", { type: "radio", name: "picture-fit", onchange: update });
  const position = el("input", { type: "range", min: 0, max: 100, value: 50, oninput: update });
  const place = labeled("Visible part", position);
  const file = el("input", { type: "file", accept: "image/png,image/jpeg,image/webp", onchange: () => {
    const chosen = file.files[0];
    file.value = "";
    if (chosen) attempt("Opening the picture…", async () => decodeImage(await importCover(chosen, longest)));
  } });
  const title = el("input", { type: "search", maxLength: 200 });
  const artist = el("input", { type: "search", maxLength: 200 });
  const search = el("div", { class: "picture-search" }, labeled("Album or song", title), labeled("Artist", artist));
  const find = el("button", { type: "submit" }, "Find pictures");
  const note = el("p", { class: "muted" });
  const results = el("div", { class: "artist-choices" });
  const status = el("p", { class: "muted", role: "status" });
  const apply = el("button", { type: "button", class: "primary", onclick: accept }, "Use this picture");
  const undo = el("button", { type: "button", onclick: () => {
    request++;
    busy = false;
    start();
  } }, "Undo");
  const reset = el("button", { type: "button", onclick: () => store(null, "The automatic picture is used again.") }, "Use automatic picture");
  const panel = el("section", { class: "picture-editor", "aria-label": "Change picture", hidden: true },
    kind, name,
    el("figure", {}, preview, el("figcaption", { class: "muted" }, "Preview in its frame")),
    el("div", { class: "picture-fit" }, el("label", {}, whole, "Whole picture"), el("label", {}, fill, "Fill the frame")), place,
    el("div", { class: "picture-buttons" }, apply, undo, reset), status,
    labeled("Your own picture (PNG, JPEG or WebP)", file),
    el("form", { onsubmit: (event) => {
      event.preventDefault();
      lookUp();
    } }, search, find, note), results);

  const image = () => candidate || (target && cover(target.id, target.item));

  function start() {
    candidate = null;
    whole.checked = true;
    position.value = 50;
    status.textContent = "";
    update();
  }

  function update() {
    if (!target) return;
    const shown = image();
    const ratio = hasPoster(target.id) ? 2 / 3 : 1;
    preview.height = 420;
    preview.width = Math.round(420 * ratio);
    const ctx = preview.getContext("2d");
    ctx.fillStyle = "#121214";
    ctx.fillRect(0, 0, preview.width, preview.height);
    if (shown) drawFitted(ctx, shown, preview.width, preview.height, fill.checked, position.value / 100);
    preview.setAttribute("aria-label", (shown ? "Preview of the picture for " : "No picture for ") + target.item.name);
    // Only useful when something is cut off.
    place.hidden = !shown || !fill.checked || Math.abs(shown.naturalWidth / shown.naturalHeight - ratio) < 0.01;
    whole.disabled = fill.disabled = busy || !shown;
    const changed = Boolean(candidate || (shown && fill.checked));
    apply.disabled = busy || !changed;
    undo.disabled = !busy && !changed;
    reset.hidden = !own(target.key);
    reset.disabled = file.disabled = find.disabled = busy;
    for (const button of results.children) button.disabled = busy;
  }

  // Runs one lookup; its answer is dropped when another entry was chosen meanwhile.
  async function attempt(message, load) {
    const mine = ++request;
    busy = true;
    status.textContent = message;
    update();
    let text = "";
    try {
      const found = await load();
      if (mine !== request) return;
      if (found instanceof Image) candidate = found;
      text = found instanceof Image ? "Press \"Use this picture\" to keep it." : found || "";
    } catch (error) {
      if (mine !== request) return;
      text = error instanceof Error && error.message ? error.message : describeError(error).text;
    }
    busy = false;
    status.textContent = text;
    update();
  }

  const choice = (label, content, load) => el("button", { type: "button", title: label, "aria-label": label,
    onclick: () => attempt("Loading the picture…", load) }, content);

  function lookUp() {
    const { id, item } = target;
    attempt("Looking for pictures…", async () => {
      const mine = request;
      let found;
      if (id === "album" || id === "song") {
        if (!title.value.trim() && !artist.value.trim()) return "Enter a title or an artist.";
        const releases = await api.calendarMusicBrainzReleases(title.value.trim(), artist.value.trim());
        found = (releases || []).map((release) => {
          const label = [release.title, release.artist, release.edition].filter(Boolean).join(" · ");
          return choice(label, label, async () => {
            const url = await api.calendarAlbumCover(null, "", null, release.id);
            if (!url) throw new Error("This release has no cover. Try another one.");
            return decodeImage(url);
          });
        });
      } else {
        const pictures = id === "artist" ? await api.calendarArtistChoices(item.name)
          : [{ label: item.name, image: await api.calendarHighlightArt(id, item.name) }];
        found = pictures.filter((picture) => picture.image)
          .map((picture) => choice(picture.label, el("img", { src: picture.image, alt: "" }), () => decodeImage(picture.image)));
      }
      if (mine !== request) return;
      results.classList.toggle("is-text", id === "album" || id === "song");
      results.replaceChildren(...found);
      return found.length ? "Choose a picture to see it in the preview." : "Nothing found. You can use a picture of your own.";
    });
  }

  function accept() {
    const shown = image();
    if (!shown) return;
    if (!fill.checked) return store(shown.src, "Picture saved.");
    const ratio = hasPoster(target.id) ? 2 / 3 : 1;
    const canvas = document.createElement("canvas");
    // As large as the part that stays, so nothing is enlarged here.
    canvas.height = Math.max(1, Math.round(Math.min(longest, shown.naturalHeight, shown.naturalWidth / ratio)));
    canvas.width = Math.max(1, Math.round(canvas.height * ratio));
    const ctx = canvas.getContext("2d");
    ctx.fillStyle = "#121214";
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    drawFitted(ctx, shown, canvas.width, canvas.height, true, position.value / 100);
    return store(canvas.toDataURL("image/jpeg", 0.92), "Picture saved.");
  }

  async function store(url, message) {
    const mine = ++request;
    busy = true;
    update();
    const saved = await save(target.key, url);
    if (mine !== request) return;
    busy = false;
    if (saved) start();
    else update();
    status.textContent = saved ? message : "The picture could not be saved on this device.";
  }

  /** Shows the editor for an entry, or hides it with null. */
  function show(next) {
    if (next?.key === target?.key && next?.id === target?.id) return;
    request++;
    busy = false;
    target = next;
    panel.hidden = !next;
    results.replaceChildren();
    if (!next) return;
    const { id, item } = next;
    kind.textContent = placeholders[id] === "Track" ? "Song" : placeholders[id];
    name.textContent = [item.name, id === "artist" ? "" : item.artist].filter(Boolean).join(" · ");
    search.hidden = id !== "album" && id !== "song";
    title.value = id === "song" ? item.cover?.name || item.name : item.name;
    artist.value = item.artist || "";
    note.textContent = "Find pictures sends " + (search.hidden ? "this name" : "the title and artist above") + " to " + services[id] + ". Your choice is saved on this device.";
    start();
  }

  return { panel, show, update: () => { if (!busy) update(); }, focus: () => name.focus() };
}
