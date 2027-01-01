// Cover pictures for walls, lists and the calendar. Pictures already on this
// PC come first and at once. Local pictures (Game Lobby
// covers, song covers, program icons) need no network. Everything else is
// looked up online only when the user turned that on, and only for covers that
// are actually on screen.
import { api } from "./api.js";
import { el } from "./dom.js";
import { icon } from "./icons.js";
import { onlineArtworkEnabled } from "./views/online-artwork.js";

const LOCAL_AT_ONCE = 8; // answers from this PC
const AT_ONCE = 3; // online
const MAX_CACHED = 200;
const RETRY_MS = 20_000; // a service may be busy or limit how much is asked at once
const MISS_MS = 5 * 60_000;
const GAMES_FRESH_MS = 60_000;
const ICONS = {
  game: "games", movie: "video", tv_show: "video", tv_episode: "video", video: "video",
  artist: "music", music_track: "music", music_album: "music", podcast: "music", podcast_episode: "music", audiobook: "music",
  custom: "clock", book: "book",
};

const LOCAL_ONLY = new Set(["video", "podcast", "podcast_episode", "audiobook", "custom"]); // never looked up online

const cache = new Map(); // key -> Promise<null | {url, source}>
let games = null; // {at, promise of Map(subject id -> game)}

const hash = (text) => {
  let n = 11;
  for (const c of String(text)) n = (n * 31 + c.codePointAt(0)) >>> 0;
  return n;
};

/** What to look for, from a recorded entry: an episode shows its show's cover. */
export function coverOf(span) {
  const kind = span.effective_subject_kind;
  if (kind === "tv_episode" && span.show_name) return { kind: "tv_show", name: span.show_name, id: span.show_subject_id };
  return { kind, name: span.effective_subject_name || "", id: span.effective_subject_id, artist: span.track_artist };
}

async function gameOf(id) {
  if (!games || Date.now() - games.at > GAMES_FRESH_MS) {
    games = { at: Date.now(), promise: api.games({ limit: 500, offset: 0 }).then((page) => new Map(page.items.map((g) => [g.subject_id, g]))) };
    games.promise.catch(() => { games = null; });
  }
  return (await games.promise).get(id);
}

/** Runs at most `most` tasks at the same time, in order. */
function line(most) {
  const waiting = [];
  let running = 0;
  return async (task) => {
    if (running >= most) await new Promise((go) => waiting.push(go));
    running += 1;
    try {
      return await task();
    } finally {
      running -= 1;
      waiting.shift()?.();
    }
  };
}
const onThisPc = line(LOCAL_AT_ONCE);
const online = line(AT_ONCE);

/** The picture as far as this PC has it; {ask} is what to look up online otherwise. */
async function lookUp({ kind, name, id, artist, coverId }) {
  const allowed = onlineArtworkEnabled();
  const fetched = async (type, title, by = null, steamId = null) => {
    if (!allowed || !title) return null;
    const url = await api.artwork(type, title, by, steamId, true);
    return url ? { url } : { ask: [type, title, by, steamId] };
  };
  switch (kind) {
    case "game": {
      const game = await gameOf(id).catch(() => null);
      if (game?.sources.includes("gamelobby")) {
        const url = await api.gameLobbyCover(game.canonical_key);
        if (url) return { url };
      }
      return fetched("game", name, null, game?.canonical_key.match(/^steam:([0-9]+)$/)?.[1]);
    }
    case "application": {
      const page = await api.subjects({ search: Array.from(name).slice(0, 100).join(""), limit: 500, offset: 0 });
      const subject = page.items.find((row) => row.id === id);
      const url = subject && await api.runningAppIcon(subject.canonical_key.replace(/^exe:/, ""));
      return url ? { url } : fetched("app", name);
    }
    case "website": return fetched("website", name);
    case "artist": return fetched("artist", name);
    case "movie": return fetched("movie", name);
    case "tv_show": return fetched("show", name);
    case "book": {
      // The saved cover first, without the network; a new one only when covers are turned on.
      if (!coverId) return null;
      const url = await api.bookCover(coverId, false, false);
      return url ? { url } : allowed ? { askBook: coverId } : null;
    }
    case "movie_banner": return fetched("movie_banner", name);
    case "tv_show_banner": return fetched("show_banner", name);
    case "music_track": {
      // Local and free of network access; a failure falls through quietly.
      const local = await api.songCover(id).catch(() => null);
      if (local?.data_uri) return { url: local.data_uri, source: local.source };
      const by = artist?.trim();
      if (!by) return null;
      const prefix = by + " - ";
      const track = name.slice(0, prefix.length).toLowerCase() === prefix.toLowerCase() ? name.slice(prefix.length) : name;
      return fetched("music", track, by);
    }
    default: return null;
  }
}

/** `wanted`: whether the picture is still needed when its turn online comes. */
async function load(item, wanted) {
  let art = await onThisPc(() => lookUp(item));
  if (art?.askBook) {
    const { askBook } = art;
    art = await online(async () => {
      if (!wanted()) throw new Error("no longer on the page");
      return { url: await api.bookCover(askBook, false, true) };
    });
  } else if (art?.ask) {
    const { ask } = art;
    art = await online(async () => {
      if (!wanted()) throw new Error("no longer on the page");
      return { url: await api.artwork(...ask) };
    });
  }
  return art?.url?.startsWith("data:image/") ? art : null;
}

function find(item, wanted = () => true) {
  // A miss counts only for the choice it was looked up with.
  const key = JSON.stringify([onlineArtworkEnabled(), item.kind, item.id, item.name, item.artist, item.coverId]);
  let found = cache.get(key);
  if (!found) {
    found = load(item, wanted);
    found.catch(() => cache.delete(key));
    // A miss may be a slow service: ask again later.
    found.then((art) => art || setTimeout(() => cache.get(key) === found && cache.delete(key), item.again ? MISS_MS : RETRY_MS - 1000), () => {});
    cache.set(key, found);
    if (cache.size > MAX_CACHED) cache.delete(cache.keys().next().value);
  }
  return found;
}

function fill(node, item) {
  const retry = () => {
    if (onlineArtworkEnabled() && !item.again && !LOCAL_ONLY.has(item.kind)) setTimeout(() => node.isConnected && fill(node, { ...item, again: true }), RETRY_MS);
  };
  find(item, () => node.isConnected).then((art) => (art ? show(node, art) : retry()), retry);
}

function show(node, art) {
  const image = el("img", { alt: "", draggable: false });
  image.addEventListener("load", () => {
    const wide = image.naturalWidth / image.naturalHeight > 1.15;
    node.classList.add("has-image");
    // Spotify's artwork is shown whole, with nothing over it and a credit near it.
    node.classList.toggle("is-whole", art.source === "spotify" || (wide && !node.classList.contains("is-square")));
    node.replaceChildren(image);
    node.dispatchEvent(new CustomEvent("cover", { bubbles: true, detail: { image, source: art.source } }));
  });
  image.src = art.url;
}

const onScreen = new IntersectionObserver((entries) => {
  for (const { isIntersecting, target } of entries) {
    if (!isIntersecting) continue;
    onScreen.unobserve(target);
    fill(target, target.coverItem);
  }
}, { rootMargin: "150px" });

/**
 * A cover: a coloured tile (with the title when `title` is set) that turns
 * into the picture once it is on screen. shape: "poster" (2:3) or "square".
 */
export function cover(item, { shape = "poster", title = false } = {}) {
  const node = el("span", { class: `cover is-${shape} tint-${hash(item.name) % 6}`, "aria-hidden": "true" },
    icon(ICONS[item.kind] || "apps"), title ? el("span", { class: "cover-title", dir: "auto" }, item.name) : null);
  node.coverItem = item;
  onScreen.observe(node);
  return node;
}

/** Adds the credit Spotify asks for as soon as one of its covers is shown. */
export function withCredit(section, first = false) {
  const credit = el("p", { class: "muted cover-credit", hidden: true }, "Covers from Spotify");
  if (first) section.prepend(credit);
  else section.append(credit);
  section.addEventListener("cover", (event) => {
    if (event.detail.source === "spotify") credit.hidden = false;
  });
  return section;
}

/**
 * The picture behind the top of a page: the wide banner of a movie or show,
 * or its cover (`picture`), blurred, until there is one or when there is none.
 */
export function backdropOf(item, picture) {
  const node = el("div", { class: "backdrop", "aria-hidden": "true" });
  picture.addEventListener("cover", ({ detail }) => {
    node.style.setProperty("--tint", tintOf(detail.image));
    node.classList.add("is-on");
    // Spotify's artwork may not be cropped or covered.
    if (detail.source !== "spotify" && !node.classList.contains("is-banner")) node.replaceChildren(el("img", { alt: "", src: detail.image.src }));
  });
  if (["movie", "tv_show"].includes(item.kind)) {
    find({ kind: `${item.kind}_banner`, name: item.name, id: item.id }).then((art) => {
      if (!art) return;
      const image = el("img", { alt: "" });
      image.addEventListener("load", () => {
        node.replaceChildren(image);
        node.classList.add("is-banner", "is-on");
      });
      image.src = art.url;
    }, () => {});
  }
  return node;
}

/** The average colour of a picture as "r g b", dimmed for a background. */
export function tintOf(image) {
  const canvas = el("canvas", { width: 12, height: 12 });
  const context = canvas.getContext("2d", { willReadFrequently: true });
  context.drawImage(image, 0, 0, 12, 12);
  const { data } = context.getImageData(0, 0, 12, 12);
  const sum = [0, 0, 0];
  let weight = 0;
  for (let i = 0; i < data.length; i += 4) {
    const w = 8 + Math.max(data[i], data[i + 1], data[i + 2]) - Math.min(data[i], data[i + 1], data[i + 2]);
    weight += w;
    for (let c = 0; c < 3; c++) sum[c] += data[i + c] * w;
  }
  return sum.map((value) => Math.round(value / weight * 0.7)).join(" ");
}
