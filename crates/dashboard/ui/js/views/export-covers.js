// Finds the covers of an export: the ones kept on this PC as soon as they are asked
// for, and the missing ones online when the user presses "Fetch artwork".
import { api } from "../api.js";
import { savedRelease } from "./musicbrainz-picker.js";
import { albumCover, coverFor } from "./export-paint.js";
import { albumKey, artistPhotoKey, highlightKey, normalize } from "./highlights.js";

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

// custom: the customCoverPicker. isOpen: false once the window is closed. changed: a cover
// arrived. albumTracks: track ids of an album (calendarHighlights).
// A job is {id, item, inRanking, wanted}; wanted() is false once it is no longer needed.
export function exportCovers({ custom, isOpen, changed, albumTracks }) {
  const covers = layeredCovers();
  const picked = new Set();
  // Local song covers: only exportable ones are ever kept here. A cover that is not
  // exportable (Spotify) is treated as absent, so it can never reach the canvas.
  const localTried = new Set();
  const localById = new Map();
  const pendingLocal = new Set();
  const localQueue = [];
  let localRunning = 0;
  let localUnavailable = false;
  const localGames = new Map();

  function pick(key, image) {
    picked.add(key);
    covers.picked.set(key, image);
    changed();
  }

  // The covers on this PC for one entry.
  function request({ id, item }) {
    if (id === "game") {
      const key = highlightKey(id, item);
      if (item.fromGameLobby && !localGames.has(key)) localGames.set(key, loadLocalGame(item));
    } else if (id === "song") {
      // A song uses its own track's cover whatever album it was captured under;
      // an album only accepts a cover captured under that album's title.
      requestLocal(highlightKey(id, item), item.trackIds);
      if (item.cover) requestAlbumLocal(item.cover);
    } else if (id === "album") requestAlbumLocal(item);
    else if (id === "artist" && item.cover) requestAlbumLocal(item.cover);
  }

  function requestAlbumLocal(album) {
    const key = albumKey(album);
    requestLocal(key, albumTracks.get(key), album.name);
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
      if (!isOpen() || localUnavailable) return;
      if (!localById.has(id)) localById.set(id, localImage(id));
      const found = await localById.get(id);
      if (!isOpen()) return;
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
      changed();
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
    if (cover?.exportable !== true || !cover.data_uri?.startsWith("data:image/") || !isOpen()) return null;
    try {
      const image = new Image();
      image.src = cover.data_uri;
      await image.decode();
      return { image, album: typeof cover.album === "string" ? cover.album : "" };
    } catch {
      return null;
    }
  }

  async function remember(key, url, saved = false) {
    if (!url || !isOpen()) return;
    const image = new Image();
    image.src = url;
    await image.decode();
    if (picked.has(key)) return covers.picked.get(key);
    // A release the user saved earlier outranks local and online covers.
    if (saved && isOpen()) {
      picked.add(key);
      covers.picked.set(key, image);
    } else covers.online.set(key, image);
    if (isOpen()) changed();
    return image;
  }

  async function loadLocalGame(game) {
    try {
      const search = Array.from(game.name).slice(0, 100).join("");
      const page = await api.games({ search, limit: 500, offset: 0 });
      const entry = page.items.find((row) => row.subject_id === game.subjectId);
      if (entry && isOpen()) await remember(highlightKey("game", game), await api.gameLobbyCover(entry.canonical_key));
    } catch {
      // A missing local cover can be looked up on request.
    }
  }

  async function albumImage(album) {
    if (!album || !isOpen()) return;
    const key = albumKey(album);
    const cover = albumCover(covers, custom.images, album);
    const releaseId = savedRelease(key);
    if (cover && !(releaseId && !custom.images.get(key) && !covers.picked.get(key))) return cover;
    if (!releaseId && !album.artist) return cover;
    return (await remember(key, await api.calendarAlbumCover(album.name, album.artist || "", null, releaseId), !!releaseId)) || cover;
  }

  async function highlightImage({ id, item, inRanking, wanted }) {
    if (id === "album") return albumImage(item);
    const key = highlightKey(id, item);
    if (id === "game") await localGames.get(key);
    const releaseId = inRanking && id === "artist" ? null : savedRelease(key);
    const cover = id === "artist" && releaseId ? covers.get(key) : coverFor(covers, custom.images, id, item, inRanking);
    const overridable = releaseId && !custom.images.get(key) && !covers.picked.get(key);
    if ((cover && !overridable) || !isOpen() || !wanted()) return cover;
    if (releaseId) return (await remember(key, await api.calendarAlbumCover(null, "", null, releaseId), true)) || cover;
    if (cover) return cover;
    if (id === "artist") return; // Photos were asked for together, in loadArtistPhotos.
    if (id !== "song") return remember(key, await api.calendarHighlightArt(id, item.name));
    const album = await albumImage(item.cover);
    if (!album && item.artist && isOpen() && wanted()) {
      return remember(key, await api.calendarAlbumCover(null, item.artist, item.name));
    }
    return album;
  }

  // All artists of the export in one go: asking one by one gets refused.
  async function loadArtistPhotos(jobs, say) {
    const names = new Map();
    for (const { id, item, wanted } of jobs) {
      if (id === "artist" && wanted() && !covers.get(artistPhotoKey(item)) && !custom.images.get(artistPhotoKey(item))) names.set(item.name.trim(), item);
    }
    if (!names.size) return false;
    say("Looking for " + (names.size === 1 ? "an artist photo…" : names.size + " artist photos…"));
    const waiting = [...names.keys()];
    let busy = false;
    // In groups of ten, so closing the export stops the rest.
    while (waiting.length && isOpen()) {
      const result = await api.calendarArtistPhotos(waiting.splice(0, 10));
      busy ||= result.busy;
      for (const [name, url] of Object.entries(result.photos)) {
        const item = names.get(name);
        if (item) await remember(artistPhotoKey(item), url).catch(() => {});
      }
    }
    return busy;
  }

  // Looks up what is missing; say(text) reports the progress and the result.
  async function fetch(jobs, say) {
    await Promise.all([custom.ready(), ...pendingLocal]);
    const busy = await loadArtistPhotos(jobs, say).catch(() => true);
    let found = 0;
    let finished = 0;
    const attempts = new Map();
    for (const job of jobs) {
      const { id, item, inRanking, wanted } = job;
      if (!isOpen()) break;
      finished++;
      if (!wanted()) continue;
      say("Checking " + finished + " of " + jobs.length + " artworks…");
      try {
        const key = id === "artist" && (inRanking || !savedRelease(highlightKey(id, item)))
          ? artistPhotoKey(item) : highlightKey(id, item);
        if (!attempts.has(key)) attempts.set(key, highlightImage(job));
        const image = await attempts.get(key);
        const fallback = !image && id === "artist" && wanted() && await albumImage(item.cover);
        if (image || fallback) found++;
      } catch {
        // Leave the labeled tile when the catalog has no usable image.
      }
    }
    say(found + " of " + jobs.length + " artwork slots filled."
      + (busy ? " The photo services did not answer for some artists. Try again in a minute." : ""));
  }

  return {
    covers, pick, request, fetch,
    ready: () => Promise.all([custom.ready(), ...pendingLocal, ...localGames.values()]),
  };
}
