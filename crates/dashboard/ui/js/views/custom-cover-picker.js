import { el, labeled } from "../dom.js";

const imageTypes = ["image/png", "image/jpeg", "image/webp"];
let database;

function openCoverDatabase() {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open("2logit-calendar-artwork", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("covers");
    request.onsuccess = () => {
      const connection = request.result;
      connection.onversionchange = () => {
        connection.close();
        database = null;
      };
      resolve(connection);
    };
    request.onerror = () => {
      database = null;
      reject(request.error);
    };
  });
}

export async function decodeImage(url) {
  const image = new Image();
  image.src = url;
  await image.decode();
  return image;
}

// longest: the longer side is made at most this many pixels.
export async function importCover(file, longest = 600) {
  if (!imageTypes.includes(file.type)) throw new Error("Choose a PNG, JPEG or WebP image.");
  if (file.size > 10 * 1024 * 1024) throw new Error("Choose an image under 10 MB.");
  try {
    const url = await new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(reader.result);
      reader.onerror = () => reject(reader.error);
      reader.readAsDataURL(file);
    });
    const image = await decodeImage(url);
    const scale = Math.min(1, longest / Math.max(image.naturalWidth, image.naturalHeight));
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(image.naturalWidth * scale));
    canvas.height = Math.max(1, Math.round(image.naturalHeight * scale));
    canvas.getContext("2d").drawImage(image, 0, 0, canvas.width, canvas.height);
    return canvas.toDataURL("image/png");
  } catch {
    throw new Error("This image could not be opened. Choose another file.");
  }
}

export function customCoverPicker(onChange) {
  const images = new Map();
  const pending = new Map();
  let change;
  const target = el("select", { onchange: () => {
    status.textContent = "";
    updateControls();
  } });
  const file = el("input", { type: "file", accept: imageTypes.join(","), onchange: () => {
    const image = file.files[0];
    file.value = "";
    if (image) updateCover(image);
  } });
  const remove = el("button", { type: "button", disabled: true, onclick: () => updateCover(null) }, "Remove custom cover");
  const status = el("p", { class: "muted", role: "status" });
  const panel = el("details", { class: "musicbrainz-picker", hidden: true },
    el("summary", {}, "Add your own cover"),
    el("p", { class: "muted" }, "Choose a PNG, JPEG or WebP up to 10 MB. Covers are saved on this device."),
    el("form", { onsubmit: (event) => event.preventDefault() },
      labeled("Used for", target), labeled("Cover image", file), remove),
    status);

  async function accessStore(mode, action) {
    const connection = await (database ??= openCoverDatabase());
    return new Promise((resolve, reject) => {
      const transaction = connection.transaction("covers", mode);
      const request = action(transaction.objectStore("covers"));
      transaction.oncomplete = () => resolve(request.result);
      transaction.onabort = () => reject(transaction.error);
    });
  }

  function updateControls() {
    target.disabled = Boolean(change);
    file.disabled = Boolean(change) || pending.has(target.value);
    remove.disabled = file.disabled || !images.get(target.value);
  }

  async function readCover(key) {
    try {
      const url = await accessStore("readonly", (store) => store.get(key));
      images.set(key, url ? await decodeImage(url) : null);
    } catch {
      images.set(key, null);
    } finally {
      pending.delete(key);
      updateControls();
      if (images.get(key)) onChange();
    }
  }

  function setTargets(choices) {
    panel.hidden = !choices.length;
    const previous = target.value;
    if (Array.from(target.options).some((option, i) => option.value !== choices[i]?.key)
      || target.options.length !== choices.length) {
      target.replaceChildren(...choices.map(({ key, label }) => el("option", { value: key }, label)));
      if (choices.some(({ key }) => key === previous)) target.value = previous;
      if (target.value !== previous) status.textContent = "";
    }
    for (const { key } of choices) {
      if (!images.has(key) && !pending.has(key)) pending.set(key, readCover(key));
    }
    updateControls();
  }

  async function saveCover(key, selectedFile, chosenUrl = null) {
    let url = chosenUrl;
    try {
      if (selectedFile) url = await importCover(selectedFile);
    } catch (error) {
      status.textContent = error.message;
      return;
    }
    try {
      const image = url ? await decodeImage(url) : null;
      await accessStore("readwrite", (store) => url ? store.put(url, key) : store.delete(key));
      images.set(key, image);
      if (target.value === key) status.textContent = image ? "Custom cover saved." : "Custom cover removed.";
      onChange();
      return true;
    } catch {
      status.textContent = "The cover could not be saved to this device.";
    }
  }

  async function updateCover(selectedFile) {
    change = saveCover(target.value, selectedFile);
    updateControls();
    await change;
    change = null;
    updateControls();
  }

  // Keep a picture the user picked from a list, or remove it with null.
  async function choose(key, url) {
    await change;
    change = saveCover(key, null, url);
    updateControls();
    const saved = await change;
    change = null;
    updateControls();
    return saved === true;
  }

  return { panel, images, setTargets, choose, ready: () => Promise.all([...pending.values(), change]) };
}
