import { el, labeled } from "../dom.js";
import { describeError } from "../api.js";

// Lets the user choose which picture stands for an artist. Pictures are only looked
// up on request; the chosen one is saved on this device like any custom cover.
export function artistImagePicker({ choices, save, chosen }) {
  const found = new Map();
  let busy = false;
  const target = el("select", { onchange: show });
  const find = el("button", { type: "button", onclick: load }, "Show images");
  const reset = el("button", { type: "button", onclick: () => pick(null) }, "Use automatic image");
  const list = el("div", { class: "artist-choices" });
  const status = el("p", { class: "muted", role: "status" });
  const panel = el("details", { class: "musicbrainz-picker", hidden: true },
    el("summary", {}, "Choose artist images"),
    el("p", { class: "muted" }, "Sends the artist's name to Deezer and Wikipedia. Your choice is saved on this device."),
    el("form", { onsubmit: (event) => event.preventDefault() }, labeled("Artist", target), find),
    list, status, reset);

  function show() {
    status.textContent = "";
    const key = target.value;
    const current = chosen(key);
    const images = found.get(key) || [];
    list.replaceChildren(...images.map(({ label, image }) => el("button", {
      type: "button", title: label, "aria-label": label, "aria-pressed": String(current?.src === image),
      disabled: busy, onclick: () => pick(image),
    }, el("img", { src: image, alt: "" }))));
    target.disabled = busy;
    find.disabled = busy || images.length > 0;
    reset.hidden = !current;
    reset.disabled = busy;
  }

  async function load() {
    const key = target.value;
    const name = target.selectedOptions[0]?.textContent;
    if (!name) return;
    busy = true;
    show();
    status.textContent = "Looking for images…";
    let result;
    try {
      const images = await choices(name);
      if (images.length) found.set(key, images);
      result = images.length ? "Click the image to use." : "No images found. You can add your own below.";
    } catch (error) {
      result = describeError(error).text;
    }
    busy = false;
    show();
    status.textContent = result;
  }

  async function pick(image) {
    busy = true;
    show();
    const saved = await save(target.value, image);
    busy = false;
    show();
    status.textContent = !saved ? "The image could not be saved to this device."
      : image ? "Image saved for this artist." : "The automatic image is used again.";
  }

  function setTargets(artists) {
    panel.hidden = !artists.length;
    const same = target.options.length === artists.length
      && artists.every(({ key }, i) => target.options[i].value === key);
    if (same) {
      reset.hidden = !chosen(target.value);
      return;
    }
    const previous = target.value;
    target.replaceChildren(...artists.map(({ key, label }) => el("option", { value: key }, label)));
    if (artists.some(({ key }) => key === previous)) target.value = previous;
    show();
  }

  return { panel, setTargets };
}
