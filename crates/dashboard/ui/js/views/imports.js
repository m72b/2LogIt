// Settings > Imports: offline imports of Spotify and YouTube history files.
// The file dialog is opened by the app and the picked path goes straight to
// the engine; this page never sees it. While an import runs, the block polls
// its status every IMPORT_POLL_MS, only while it is on the page and the
// window is visible. State (list, open confirmation) lives in variables and
// the list is repainted from it, so a poll never loses an open confirm box.
import { api, describeError } from "../api.js";
import { badge, el } from "../dom.js";
import { formatBytes, formatTime } from "../format.js";

const IMPORT_POLL_MS = 500;

const KIND_NAMES = {
  spotify_extended: "Spotify, extended streaming history",
  spotify_account: "Spotify, account data",
  youtube: "YouTube",
};
const STATE = {
  running: ["Running", "info"],
  done: ["Done", "ok"],
  guard: ["On hold", "warn"],
  failed: ["Failed", "warn"],
  cancelled: ["Cancelled", ""],
};
const PHASE_TEXT = {
  checking: "Checking the file (nothing is added yet)…",
  writing: "Adding to your history…",
  finishing: "Finishing up…",
};

const errText = (err) => {
  const d = describeError(err);
  return `${d.title}: ${d.text}`;
};
const asList = (res) => (Array.isArray(res) ? res : (res && res.items) || []);
// Accept and remove run in steps inside one request; a request timeout keeps the work done so far.
const partlyDone = (err) => Boolean(err) && (err.code === "timeout" || err.code === "unavailable");
const refreshedList = async (fallback) => {
  try {
    return asList(await api.imports());
  } catch {
    return fallback;
  }
};
const num = (n) => Number(n).toLocaleString("en-US");
const day = (ms) => formatTime(ms).slice(0, 10);

/** "1,234 plays added, 56 already recorded, 78 skipped (under 30 s), 9 private session". */
export function countsText(rec) {
  const c = rec.counts;
  const youtube = rec.kind === "youtube";
  const unit = youtube ? ["view", "views"] : ["play", "plays"];
  const word = (n) => (n === 1 ? unit[0] : unit[1]);
  const parts = [`${num(c.inserted)} ${word(c.inserted)} added`];
  if (c.already_present) parts.push(`${num(c.already_present)} already recorded`);
  if (c.skipped_short) parts.push(`${num(c.skipped_short)} skipped (under 30 s)`);
  if (c.skipped_private) parts.push(`${num(c.skipped_private)} private session`);
  if (c.skipped_live) parts.push(`${num(c.skipped_live)} skipped (already tracked live on this PC)`);
  if (c.skipped_ads) parts.push(`${num(c.skipped_ads)} skipped (ads)`);
  if (c.skipped_removed) parts.push(`${num(c.skipped_removed)} skipped (removed or private videos)`);
  if (c.skipped_other) parts.push(`${num(c.skipped_other)} skipped (other entries)`);
  if (c.hidden) parts.push(`${num(c.hidden)} earlier ${word(c.hidden)} hidden (this newer file no longer has them)`);
  if (c.unhidden) parts.push(`${num(c.unhidden)} shown again`);
  return `${parts.join(", ")}. ${num(c.entries)} entries read.`;
}

function howTo(items) {
  const open = items.length === 0;
  return [
    el(
      "details",
      { class: "howto", open },
      el("summary", {}, "How to get your Spotify history"),
      el(
        "ol",
        { class: "steps" },
        el("li", {}, "On spotify.com, open Account > Privacy settings and request \"Extended streaming history\"."),
        el("li", {}, "Spotify emails you a download link within a few days. Download the ZIP file (you do not need to unpack it)."),
        el("li", {}, "Press \"Import Spotify history…\" here and pick that ZIP."),
      ),
      el(
        "p",
        { class: "muted" },
        "The shorter \"Account data\" export also works, but it only covers the last year and has less detail (end times to the minute).",
      ),
    ),
    el(
      "details",
      { class: "howto", open },
      el("summary", {}, "How to get your YouTube history"),
      el(
        "ol",
        { class: "steps" },
        el("li", {}, "Open Google Takeout (takeout.google.com) and press \"Deselect all\", then select only \"YouTube and YouTube Music\"."),
        el("li", {}, "Under \"All YouTube data included\", keep only \"history\"."),
        el("li", {}, "Under \"Multiple formats\", change the history format from HTML to JSON."),
        el("li", {}, "Create the export as ZIP, download it, and pick it (or watch-history.json) with \"Import YouTube history…\"."),
      ),
      el(
        "p",
        { class: "muted" },
        "With only \"history\" selected the download is small. Already have a large export with your videos in it? Any size works: " +
          "select all of its ZIP parts together. 2LogIt finds the small history file and leaves the videos alone; nothing is unpacked or copied.",
      ),
      el(
        "p",
        { class: "muted" },
        "YouTube's file only says what you opened and when, not how long you watched. These show up as views in Media, not in time totals.",
      ),
    ),
  ];
}

export function importsBlock() {
  let items = [];
  let loaded = false;
  let loadError = null;
  let picking = false;
  let confirming = null; // {id, action: "remove" | "accept"}
  let timer = null;
  let busy = false;
  let focusConfirm = false;
  let helpDone = false;

  const notice = el("div", {});
  const list = el("div", {});
  const help = el("div", {});
  const spotify = el("button", { type: "button", class: "primary" }, "Import Spotify history…");
  const youtube = el("button", { type: "button", class: "primary" }, "Import YouTube history…");
  const other = el("button", { type: "button" }, "Other file…");
  const root = el(
    "section",
    { class: "settings-block wide", "aria-label": "Imports" },
    el("h2", {}, "Imports"),
    el(
      "p",
      { class: "muted" },
      "Add your listening and watching history from before 2LogIt, from files you download from Spotify and Google. " +
        "Nothing is uploaded: the file is read on this PC only. IP addresses, country, device and web addresses in it are " +
        "thrown away, and plays from a private session or shorter than 30 s are skipped.",
    ),
    help,
    el("div", { class: "toolbar" }, spotify, youtube, other),
    notice,
    list,
  );

  const say = (kind, text) => notice.replaceChildren(text ? el("p", { class: `notice ${kind}`, role: kind === "err" ? "alert" : "status" }, text) : "");
  const anyRunning = () => items.some((i) => i.state === "running");

  function syncButtons() {
    const off = picking || anyRunning();
    for (const b of [spotify, youtube, other]) b.disabled = off;
  }

  // ---- polling

  const stopPolling = () => {
    if (timer) clearInterval(timer);
    timer = null;
  };
  function startPolling() {
    if (timer) return;
    timer = setInterval(tick, IMPORT_POLL_MS);
  }
  async function tick() {
    if (!root.isConnected) {
      stopPolling();
      return;
    }
    if (document.hidden || busy) return;
    const running = items.filter((i) => i.state === "running");
    if (running.length === 0) {
      stopPolling();
      return;
    }
    busy = true;
    try {
      for (const r of running) {
        const fresh = await api.importStatus(r.id);
        items = items.map((i) => (i.id === fresh.id ? fresh : i));
      }
    } catch (err) {
      say("err", errText(err));
      stopPolling();
    } finally {
      busy = false;
    }
    if (!root.isConnected) return;
    paint();
    if (!anyRunning()) stopPolling();
  }

  // ---- list

  function confirmBox(rec) {
    const cancel = el("button", { type: "button" }, "Cancel");
    cancel.addEventListener("click", () => {
      confirming = null;
      paint();
    });
    if (confirming.action === "remove") {
      const ok = el("button", { type: "button", class: "danger" }, "Remove import");
      ok.addEventListener("click", async () => {
        ok.disabled = true;
        cancel.disabled = true;
        try {
          items = asList(await api.removeImport(rec.id));
          confirming = null;
          say("ok", "The import was removed.");
        } catch (err) {
          confirming = null;
          if (partlyDone(err)) {
            items = await refreshedList(items);
            say("err", "Removing a large import takes several steps. Part of it is done; choose Remove again to continue.");
          } else {
            say("err", errText(err));
          }
        }
        paint();
      });
      return el(
        "div",
        { class: "confirm-box", role: "alertdialog", "aria-label": "Confirm removing the import" },
        el("p", { class: "empty-title" }, "Remove this import?"),
        el(
          "p",
          {},
          "The plays from this file are removed from your history, unless another import also contains them. " +
            "Anything this import hid comes back. This cannot be undone; to get them back, import the file again.",
        ),
        el("div", { class: "toolbar" }, ok, cancel),
      );
    }
    const ok = el("button", { type: "button", class: "danger" }, "Accept changes");
    ok.addEventListener("click", async () => {
      ok.disabled = true;
      cancel.disabled = true;
      try {
        await api.importAcceptChanges(rec.id);
        items = asList(await api.imports());
        say("ok", "The changes were applied.");
      } catch (err) {
        if (partlyDone(err)) {
          items = await refreshedList(items);
          say("err", "Applying a large change takes several steps. Part of it is done; choose Accept changes again to continue.");
        } else {
          say("err", errText(err));
        }
      }
      confirming = null;
      paint();
    });
    return el(
      "div",
      { class: "confirm-box", role: "alertdialog", "aria-label": "Confirm accepting the changes" },
      el("p", { class: "empty-title" }, "Apply the changes from this file?"),
      el(
        "p",
        {},
        `Earlier imported plays that this file no longer contains (${num(rec.counts.pending_hide)}) will be hidden from your history. ` +
          "Only accept this if you meant to replace your earlier import, for example with a newer export.",
      ),
      el("div", { class: "toolbar" }, ok, cancel),
    );
  }

  function progressBlock(rec, cancelBtn) {
    const p = rec.progress;
    const parts = [el("p", {}, p ? PHASE_TEXT[p.phase] || p.phase : "Starting…")];
    if (p && p.bytes_total > 0) {
      parts.push(
        el("progress", { class: "import-progress", max: p.bytes_total, value: Math.min(p.bytes_done, p.bytes_total), "aria-label": "Import progress" }),
        el("p", { class: "muted" }, `${formatBytes(p.bytes_done)} of ${formatBytes(p.bytes_total)}, ${num(p.entries_done)} entries so far`),
      );
    } else {
      parts.push(el("progress", { class: "import-progress", "aria-label": "Import progress" }));
    }
    parts.push(el("div", { class: "toolbar" }, cancelBtn));
    return parts;
  }

  function card(rec) {
    const [stateText, stateKind] = STATE[rec.state] || [rec.state, ""];
    const kindName = rec.kind ? KIND_NAMES[rec.kind] || rec.kind : rec.state === "running" ? "Reading a file" : "File type unknown";
    const parts = [
      el(
        "div",
        { class: "cand-head" },
        el("strong", {}, kindName),
        el("span", { class: "badges" }, badge(stateText, stateKind)),
      ),
    ];
    const facts = [el("span", {}, `Imported ${formatTime(rec.started_utc_ms).slice(0, 16)}`)];
    if (rec.window_from_utc_ms !== null && rec.window_from_utc_ms !== undefined && rec.window_to_utc_ms !== null && rec.window_to_utc_ms !== undefined) {
      facts.push(el("span", {}, `Covers ${day(rec.window_from_utc_ms)} to ${day(rec.window_to_utc_ms)}`));
    }
    parts.push(el("div", { class: "cand-facts" }, facts));

    const actions = el("div", { class: "toolbar" });
    if (rec.state === "running") {
      const cancel = el("button", { type: "button" }, "Cancel import");
      cancel.addEventListener("click", async () => {
        cancel.disabled = true;
        try {
          await api.cancelImport(rec.id);
          const fresh = await api.importStatus(rec.id);
          items = items.map((i) => (i.id === fresh.id ? fresh : i));
        } catch (err) {
          say("err", errText(err));
        }
        paint();
      });
      parts.push(...progressBlock(rec, cancel));
      return el("section", { class: "server-card", "aria-label": kindName }, parts);
    }
    if (rec.counts.entries > 0 || rec.counts.imported > 0) parts.push(el("p", {}, countsText(rec)));
    if (rec.message) parts.push(el("p", { class: rec.state === "failed" || rec.state === "guard" ? "warn-text" : "muted", role: rec.state === "failed" ? "alert" : null }, rec.message));
    if (rec.state === "guard") {
      const accept = el("button", { type: "button", class: "danger" }, "Accept changes…");
      accept.addEventListener("click", () => {
        confirming = { id: rec.id, action: "accept" };
        focusConfirm = true;
        paint();
      });
      actions.append(accept);
    }
    const remove = el("button", { type: "button" }, "Remove…");
    remove.addEventListener("click", () => {
      confirming = { id: rec.id, action: "remove" };
      focusConfirm = true;
      paint();
    });
    actions.append(remove);
    parts.push(actions);
    if (confirming && confirming.id === rec.id) parts.push(confirmBox(rec));
    return el("section", { class: "server-card", "aria-label": kindName }, parts);
  }

  function paint() {
    syncButtons();
    if (loaded && !helpDone) {
      helpDone = true; // painted once, so a poll never closes a section the user opened
      help.replaceChildren(...howTo(items));
    }
    if (loadError) {
      list.replaceChildren(el("p", { class: "warn-text", role: "alert" }, `Could not read your imports: ${errText(loadError)}`));
      return;
    }
    if (!loaded) {
      list.replaceChildren(el("p", { class: "muted" }, "Loading imports…"));
      return;
    }
    if (items.length === 0) {
      list.replaceChildren(el("p", { class: "muted" }, "No files imported yet."));
      return;
    }
    list.replaceChildren(el("h3", {}, "Past imports"), ...items.map(card));
    if (focusConfirm) {
      focusConfirm = false;
      const last = list.querySelector(".confirm-box .toolbar button:last-child");
      if (last) last.focus();
    }
  }

  async function pick(kind) {
    say("ok", "");
    picking = true;
    syncButtons();
    try {
      const rec = await api.importPickFile(kind);
      if (rec) {
        items = [rec, ...items.filter((i) => i.id !== rec.id)];
        loaded = true;
        loadError = null;
        startPolling();
      }
    } catch (err) {
      say("err", errText(err));
      // The engine may have started the import before the request timed out.
      if (partlyDone(err)) {
        items = await refreshedList(items);
        if (anyRunning()) startPolling();
      }
    } finally {
      picking = false;
      paint();
    }
  }
  spotify.addEventListener("click", () => pick("spotify"));
  youtube.addEventListener("click", () => pick("youtube"));
  other.addEventListener("click", () => pick("auto"));
  const onVisible = () => {
    // The block is rebuilt on every Settings visit: drop this listener once it is gone.
    if (!root.isConnected) {
      document.removeEventListener("visibilitychange", onVisible);
      return;
    }
    if (!document.hidden && anyRunning()) tick();
  };
  document.addEventListener("visibilitychange", onVisible);

  paint();
  (async () => {
    try {
      items = asList(await api.imports());
      loadError = null;
    } catch (err) {
      loadError = err;
    }
    loaded = true;
    paint();
    if (anyRunning()) startPolling();
  })();
  return root;
}
