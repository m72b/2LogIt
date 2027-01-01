// Status and rating of a show, movie, game or book: a status pick and five
// stars with half steps. With nothing set, the pick says "Set status" and the
// stars are empty. Both can be cleared. Rating a movie also sets Finished.
import { describeError } from "./api.js";
import { el } from "./dom.js";
import { icon } from "./icons.js";

export const STATUSES = ["planned", "in_progress", "finished", "on_hold", "dropped"];
const WORDS = {
  watch: ["Want to watch", "Watching", "Finished", "On hold", "Dropped"],
  play: ["Want to play", "Playing", "Finished", "On hold", "Dropped"],
  read: ["Want to read", "Reading", "Finished", "On hold", "Dropped"],
};
const VERB = { movie: "watch", tv_show: "watch", show: "watch", game: "play", book: "read" };
const KEY_STEP = 350; // ms the keyboard waits for more arrow presses before saving

/** [[id, words], ...] for a subject kind ("movie", "tv_show", "game" or "book"). */
export const statusWords = (kind) => STATUSES.map((id, i) => [id, WORDS[VERB[kind] || "watch"][i]]);

export const statusLabel = (kind, status) => (status ? statusWords(kind).find(([id]) => id === status)?.[1] ?? "" : "");

/** "4.5 of 5" for a rating of 1 to 10. */
export const ratingText = (rating) => `${rating / 2} of 5`;

function starNodes() {
  return Array.from({ length: 5 }, () => el("span", { class: "star is-empty" },
    el("span", { class: "star-back" }, icon("star")), el("span", { class: "star-front" }, icon("star"))));
}

function paintStars(nodes, value) {
  nodes.forEach((node, i) => {
    const fill = Math.max(0, Math.min(2, value - 2 * i));
    node.className = `star ${fill === 2 ? "is-full" : fill === 1 ? "is-half" : "is-empty"}`;
  });
}

/** Small read-only stars for a card; null when there is no rating. */
export function smallStars(rating) {
  if (rating === null || rating === undefined) return null;
  const nodes = starNodes();
  paintStars(nodes, rating);
  return el("span", { class: "stars is-small", role: "img", "aria-label": `Rated ${ratingText(rating)}` }, nodes);
}

/**
 * Five stars with half steps, as a slider for the keyboard and screen readers
 * (arrows: half a star, Home or Delete: no rating). `onChange(rating)` gets
 * 1 to 10 or null: at once for a click, after a short rest for the keyboard.
 */
export function ratingInput({ value = null, onChange, label = "Rating" }) {
  let shown = value || 0;
  let timer = null;
  const nodes = starNodes();
  const slider = el("div", { class: "stars", role: "slider", tabIndex: 0, "aria-label": label, "aria-valuemin": 0, "aria-valuemax": 10, "aria-orientation": "horizontal" }, nodes);
  const text = el("span", { class: "rating-text muted", "aria-hidden": "true" });
  const clear = el("button", { type: "button", class: "quiet rating-clear", "aria-label": `Clear ${label.toLowerCase()}` }, "Clear");
  const node = el("div", { class: "rating" }, slider, text, clear);

  function paint(preview = shown) {
    paintStars(nodes, preview);
    slider.setAttribute("aria-valuenow", String(shown));
    slider.setAttribute("aria-valuetext", shown ? `${ratingText(shown)} stars` : "Not rated");
    text.textContent = preview ? ratingText(preview) : "";
    clear.hidden = !shown;
  }
  const flush = () => {
    if (timer === null) return;
    clearTimeout(timer);
    timer = null;
    onChange(shown || null);
  };
  function choose(next, soon) {
    shown = next;
    paint();
    if (soon) {
      clearTimeout(timer);
      timer = null;
      onChange(shown || null);
    } else {
      clearTimeout(timer);
      timer = setTimeout(flush, KEY_STEP);
    }
  }
  const at = (event) => {
    const box = slider.getBoundingClientRect();
    const place = Math.max(0, Math.min(1, (event.clientX - box.left) / box.width)) * 5;
    return Math.max(1, Math.min(10, Math.floor(place) * 2 + (place - Math.floor(place) < 0.5 ? 1 : 2)));
  };
  slider.addEventListener("pointermove", (event) => paint(at(event)));
  slider.addEventListener("pointerleave", () => paint());
  slider.addEventListener("click", (event) => {
    const next = at(event);
    choose(next === shown ? 0 : next, true);
    paint(shown);
  });
  slider.addEventListener("keydown", (event) => {
    const steps = { ArrowRight: 1, ArrowUp: 1, ArrowLeft: -1, ArrowDown: -1 };
    let next = null;
    if (event.key in steps) next = Math.max(0, Math.min(10, shown + steps[event.key]));
    else if (event.key === "Home" || event.key === "Delete" || event.key === "Backspace") next = 0;
    else if (event.key === "End") next = 10;
    if (next === null || event.altKey || event.ctrlKey || event.metaKey) return;
    event.preventDefault();
    if (next !== shown) choose(next, false);
  });
  slider.addEventListener("blur", flush);
  clear.addEventListener("click", () => {
    choose(0, true);
    slider.focus();
  });
  paint();
  return {
    node,
    get: () => shown || null,
    /** A keyboard change that is not handed on yet. */
    waiting: () => timer !== null,
    /** Show a value without calling onChange (after a save or a failure). */
    set(next) {
      clearTimeout(timer);
      timer = null;
      shown = next || 0;
      paint();
    },
  };
}

/** The status as a pick: quiet "Set status" with nothing set, filled with the status's words otherwise. */
export function statusPick({ kind, value = null, onChange, label = "Status" }) {
  const none = el("option", { value: "" });
  const select = el("select", { class: "status-select", "aria-label": label }, none,
    statusWords(kind).map(([id, words]) => el("option", { value: id }, words)));
  const node = el("span", { class: "status-pick" }, select, icon("chevron"));
  const paint = (status) => {
    select.value = status || "";
    none.textContent = status ? "No status" : "Set status";
    node.classList.toggle("is-set", Boolean(status));
  };
  select.addEventListener("change", () => {
    paint(select.value || null);
    onChange(select.value || null);
  });
  paint(value);
  return { node, select, get: () => select.value || null, set: paint };
}

/** A filter for a wall: "Any status" or one of the statuses. */
export function statusFilter(kind, value, onChange) {
  const select = el("select", { "aria-label": "Status" }, el("option", { value: "" }, "Any status"),
    statusWords(kind).map(([id, words]) => el("option", { value: id }, words)));
  select.value = value || "";
  select.addEventListener("change", () => onChange(select.value || null));
  return select;
}

/**
 * Status and stars that save at once. `save(status, rating)` resolves to the
 * saved {status, rating}; when it fails, both go back to what was saved
 * before, with a line that says so.
 */
export function markControl({ kind, mark, save }) {
  let confirmed = { status: mark?.status ?? null, rating: mark?.rating ?? null };
  let queue = Promise.resolve();
  let pending = 0;
  const note = el("p", { class: "notice err mark-note", role: "alert", hidden: true });
  const status = statusPick({ kind, value: confirmed.status, onChange: (value) => change({ status: value }) });
  const rating = ratingInput({ value: confirmed.rating, onChange: (value) => change({ rating: value }) });

  function change(part) {
    pending += 1;
    queue = queue.then(async () => {
      const want = { ...confirmed, ...part }; // on top of what was really saved
      // Rating a movie means it was watched; "Dropped" stays, people rate those too.
      if (kind === "movie" && part.rating && want.status !== "dropped") want.status = "finished";
      try {
        if (want.status !== confirmed.status || want.rating !== confirmed.rating) {
          const saved = await save(want.status, want.rating);
          confirmed = { status: saved.status ?? null, rating: saved.rating ?? null };
          note.hidden = true;
        }
      } catch (err) {
        const d = describeError(err);
        note.textContent = `Could not save: ${d.text}`;
        note.hidden = false;
      } finally {
        pending -= 1;
        if (pending === 0) {
          status.set(confirmed.status);
          if (!rating.waiting()) rating.set(confirmed.rating);
        }
      }
    });
  }
  return el("div", { class: "mark" }, el("div", { class: "mark-row" }, status.node, rating.node), note);
}
