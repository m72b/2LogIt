// Settings > Music services: Spotify play history and Last.fm scrobbles.
// Modelled on media-servers.js: each card repaints only its status part while
// polling, so a form the user is typing into is never replaced. Polling stops
// when the block leaves the page or the window is hidden. Keys are typed into
// password fields that are cleared as soon as the call is made.
import { api } from "../api.js";
import { badge, el, keyValues } from "../dom.js";
import { formatBytes } from "../format.js";
import { asList, errText, message, pollWhileConnected, when } from "./media-servers.js";

const SIGN_IN_POLL_MS = 2000;
const SPOTIFY_REDIRECT_URI = "http://127.0.0.1:47821/2logit/spotify/callback";
const LASTFM_URL = "https://www.last.fm";
const GUIDE_URLS = {
  spotify: "https://github.com/m72b/2LogIt/blob/main/docs/guides/spotify-setup.md",
  lastfm: "https://github.com/m72b/2LogIt/blob/main/docs/guides/lastfm-setup.md",
};

const KIND_NAMES = { spotify: "Spotify", lastfm: "Last.fm" };
const STATE = {
  off: ["Off", ""],
  signed_out: ["Signed out", "warn"],
  idle: ["Up to date", "ok"],
  syncing: ["Syncing", "info"],
  auth_failed: ["Sign-in refused", "warn"],
  error: ["Error", "warn"],
  rate_limited: ["Waiting (rate limit)", "warn"],
  capped: ["Stopped at storage limit", "warn"],
};

const clock = (seconds) => `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;

// ----------------------------------------------------------- small helpers

/** The text, a Copy button and a short result, for an address the page cannot open itself. */
function copyRow(text) {
  const hint = el("span", { class: "muted", role: "status" });
  const button = el("button", { type: "button" }, "Copy");
  button.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(text);
      hint.textContent = "Copied.";
    } catch {
      hint.textContent = "Could not copy; select the text and copy it by hand.";
    }
    button.focus();
  });
  return el("div", { class: "toolbar addon-url" }, el("code", { class: "mono" }, text), button, hint);
}

/** The full guide for a service: the dashboard cannot open web addresses, so the address is copied. */
function guideRow(kind) {
  return el(
    "div",
    {},
    el("p", { class: "muted" }, `Full guide with every step (copy this address into your browser): `),
    copyRow(GUIDE_URLS[kind]),
  );
}

/**
 * The credit Last.fm's terms require: "Powered by AudioScrobbler" with a link
 * to last.fm. The window cannot open web addresses, so a click copies the
 * address instead of navigating away from 2LogIt.
 */
export function lastfmCredit() {
  const hint = el("span", { class: "muted", role: "status" });
  const link = el("a", { href: LASTFM_URL, rel: "noopener noreferrer" }, "AudioScrobbler");
  link.addEventListener("click", async (e) => {
    e.preventDefault();
    try {
      await navigator.clipboard.writeText(LASTFM_URL);
      hint.textContent = ` ${LASTFM_URL} copied; paste it into your browser.`;
    } catch {
      hint.textContent = ` ${LASTFM_URL}`;
    }
  });
  return el("p", { class: "muted" }, "Powered by ", link, ".", hint);
}

function field(label, id, input, extra) {
  return el("label", { class: `field${extra ? ` ${extra}` : ""}`, for: id }, el("span", { class: "muted" }, label), Object.assign(input, { id }));
}

// ------------------------------------------------------------------ cards

function serviceCard(initial, refreshAll) {
  let rec = initial;
  const info = el("div", {});
  const actions = el("div", { class: "toolbar" });
  const slot = el("div", {}); // forms, sign-in progress, confirmations, results
  const root = el("section", { class: "server-card", "aria-label": initial.display_name }, info, actions, slot);
  const isSpotify = initial.kind === "spotify";
  let actionsKey = "";
  let signInTimer = null;
  let signInRun = 0;

  const stopSignIn = () => {
    signInRun += 1;
    if (signInTimer) clearInterval(signInTimer);
    signInTimer = null;
  };

  const run = async (button, label, fn) => {
    button.disabled = true;
    const text = button.textContent;
    button.textContent = label;
    try {
      await fn();
    } catch (err) {
      message(slot, "err", errText(err));
    } finally {
      button.disabled = false;
      button.textContent = text;
    }
  };

  // ---- info (repainted on every poll)

  function paintInfo() {
    let [stateText, stateKind] = STATE[rec.state] || [rec.state, ""];
    if (!isSpotify && rec.state === "signed_out") stateText = "No API key";
    const c = rec.counts;
    const bf = rec.backfill;
    const parts = [
      el(
        "div",
        { class: "cand-head" },
        el("strong", {}, rec.display_name),
        el("span", { class: "badges" }, [
          badge(KIND_NAMES[rec.kind] || rec.kind, "info"),
          badge(stateText, stateKind),
          rec.enabled ? null : badge("switched off", ""),
        ]),
      ),
    ];
    const rows = [];
    if (isSpotify) {
      rows.push(["Spotify account", rec.signed_in ? rec.account_name || "(unnamed account)" : "not signed in"]);
      rows.push(["Client ID", rec.client_id || "-"]);
    } else {
      rows.push(["Last.fm profile", rec.username || "-"]);
      rows.push(["API key", rec.signed_in ? "stored (encrypted on this PC)" : "not entered"]);
    }
    rows.push([
      "Last sync",
      el(
        "span",
        {},
        rec.syncing ? badge("syncing", "info") : null,
        rec.syncing ? " " : "",
        when(rec.last_sync_success_utc_ms),
        rec.last_sync_attempt_utc_ms !== rec.last_sync_success_utc_ms && rec.last_sync_attempt_utc_ms !== null
          ? ` (last attempt ${when(rec.last_sync_attempt_utc_ms)})`
          : "",
      ),
    ]);
    if (rec.enabled && rec.signed_in && rec.next_sync_utc_ms !== null && rec.next_sync_utc_ms !== undefined) {
      rows.push(["Next sync", when(rec.next_sync_utc_ms)]);
    }
    rows.push([
      "Plays",
      `${c.imported} stored` +
        (c.last_inserted ? `; last sync added ${c.last_inserted}` : "") +
        (c.last_skipped_live ? `, ${c.last_skipped_live} already recorded live on this PC` : "") +
        (c.last_skipped_duplicate ? `, ${c.last_skipped_duplicate} already known from another source` : "") +
        (c.last_replaced ? `, ${c.last_replaced} Last.fm plays replaced by Spotify` : "") +
        (c.last_skipped_short ? `, ${c.last_skipped_short} under 30 s skipped` : ""),
    ]);
    if (!isSpotify && bf) {
      const total = bf.pages_total;
      const bar = el("progress", {
        class: "import-progress",
        max: total && total > 0 ? total : undefined,
        value: total && total > 0 ? Math.min(bf.pages_done, total) : undefined,
        "aria-label": "Last.fm history read",
      });
      const text = bf.done
        ? `Whole history read${bf.scrobbles_total ? ` (${bf.scrobbles_total} scrobbles)` : ""}.`
        : total
          ? `Page ${bf.pages_done} of ${total}` + (bf.scrobbles_total ? `, ${bf.scrobbles_total} scrobbles in all` : "")
          : bf.pages_done > 0
            ? `${bf.pages_done} pages read so far`
            : "Not started yet";
      rows.push([
        "History",
        bf.done ? text : el("div", {}, bar, el("div", { class: "muted" }, text, rec.enabled ? " – a large history takes hours; it continues by itself." : "")),
      ]);
    }
    if (!isSpotify && rec.stored_bytes !== null && rec.stored_bytes !== undefined && rec.cap_bytes) {
      rows.push([
        "Stored Last.fm data",
        el(
          "div",
          {},
          el("progress", {
            class: "import-progress",
            max: rec.cap_bytes,
            value: Math.min(rec.stored_bytes, rec.cap_bytes),
            "aria-label": "Stored Last.fm data against the limit",
          }),
          el("div", { class: "muted" }, `about ${formatBytes(rec.stored_bytes)} of ${formatBytes(rec.cap_bytes)} (Last.fm's terms allow 100 MB)`),
        ),
      ]);
    }
    if (!isSpotify && rec.now_playing) {
      const np = rec.now_playing;
      rows.push(["Playing now", `${np.artist} – ${np.title}${np.album ? ` (${np.album})` : ""}; not counted until scrobbled`]);
    }
    parts.push(keyValues(rows));

    if (rec.rate_limited_until_utc_ms !== null && rec.rate_limited_until_utc_ms !== undefined && rec.state === "rate_limited") {
      parts.push(
        el(
          "p",
          { class: "warn-text", role: "status" },
          `${KIND_NAMES[rec.kind]} asked 2LogIt to wait until ${when(rec.rate_limited_until_utc_ms)}. Nothing is lost; it continues by itself.`,
        ),
      );
    }
    if (rec.quota_exceeded) {
      parts.push(
        el(
          "p",
          { class: "warn-text", role: "alert" },
          "Your Spotify app has used up its allowance (quota). This usually clears by itself after a while; Sync now will not help before then.",
        ),
      );
    }
    if (rec.state === "capped") {
      parts.push(
        el(
          "p",
          { class: "warn-text", role: "alert" },
          "Importing stopped because the stored Last.fm data reached about 90 MB; Last.fm's terms allow at most 100 MB. Plays already stored are kept.",
        ),
      );
    }
    if (rec.last_error) parts.push(el("p", { class: "warn-text", role: "alert" }, `Problem: ${rec.last_error}`));
    if (!isSpotify) parts.push(lastfmCredit());
    info.replaceChildren(...parts);
  }

  // ---- Spotify sign-in (polls only while this card is on the page)

  function spotifySignIn() {
    stopSignIn();
    const mine = signInRun;
    const status = el("div", {});
    slot.replaceChildren(status);

    const fail = (kindText, text, retry) => {
      const parts = [el("p", { class: "notice err", role: "alert" }, `${kindText}${text ? `: ${text}` : ""}`)];
      if (retry) {
        const again = el("button", { type: "button", class: "primary" }, "Try again");
        again.addEventListener("click", spotifySignIn);
        parts.push(el("div", { class: "toolbar" }, again));
      }
      status.replaceChildren(...parts);
    };

    const begin = async () => {
      status.replaceChildren(el("p", { class: "muted", role: "status" }, "Opening Spotify in your browser…"));
      let start;
      try {
        start = await api.spotifySignInStart(rec.id);
      } catch (err) {
        if (mine === signInRun) fail("Could not start the sign-in", errText(err), true);
        return;
      }
      if (mine !== signInRun) return;
      const countdown = el("span", {});
      const cancel = el("button", { type: "button" }, "Cancel");
      cancel.addEventListener("click", () => {
        stopSignIn();
        slot.replaceChildren();
      });
      status.replaceChildren(
        el(
          "div",
          { class: "form-box" },
          el("p", { role: "status" }, "Waiting for you to approve in the browser… expires in ", countdown),
          el("p", { class: "muted" }, "Spotify's page opened in your browser. Approve the access there; you can then close that tab."),
          el("div", { class: "toolbar" }, cancel),
        ),
      );
      const paintCountdown = () => {
        countdown.textContent = clock(Math.max(0, Math.round((start.expires_utc_ms - Date.now()) / 1000)));
      };
      paintCountdown();
      let ticks = 0;
      let inFlight = false;
      signInTimer = setInterval(async () => {
        if (mine !== signInRun || !status.isConnected) {
          if (mine === signInRun) stopSignIn();
          return;
        }
        paintCountdown();
        ticks += 1;
        if (ticks % (SIGN_IN_POLL_MS / 1000) !== 0 || inFlight) return;
        inFlight = true;
        try {
          const res = await api.spotifySignInPoll(rec.id, start.sign_in_id);
          if (mine !== signInRun || res.state === "waiting") return;
          stopSignIn();
          if (res.state === "granted") {
            if (res.service) rec = res.service;
            actionsKey = "";
            slot.replaceChildren(el("p", { class: "notice ok", role: "status" }, `Signed in to Spotify${rec.account_name ? ` as ${rec.account_name}` : ""}. The first sync has started.`));
            paintInfo();
            paintActions();
          } else if (res.state === "denied") {
            fail("You declined the access on Spotify's page", "", true);
          } else if (res.state === "expired") {
            fail("The sign-in took too long and expired", "", true);
          } else {
            fail("Sign-in failed", res.message || "Spotify did not accept the sign-in.", true);
          }
        } catch (err) {
          if (mine === signInRun) {
            stopSignIn();
            fail("Could not check the sign-in", errText(err), true);
          }
        } finally {
          inFlight = false;
        }
      }, 1000);
    };
    begin();
  }

  // ---- change the Client ID / API key

  function configureForm() {
    stopSignIn();
    const input = el("input", { type: isSpotify ? "text" : "password", autocomplete: "off", spellcheck: false });
    const save = el("button", { type: "button", class: "primary" }, "Save");
    const cancel = el("button", { type: "button" }, "Cancel");
    const submit = async () => {
      const value = input.value.trim();
      if (value === "") {
        message(slot, "err", isSpotify ? "Enter the Client ID." : "Enter the API key.");
        return;
      }
      if (isSpotify && !/^[0-9a-fA-F]{32}$/.test(value)) {
        message(slot, "err", "A Spotify Client ID is 32 letters and digits (0-9, a-f).");
        return;
      }
      input.value = ""; // never kept longer than the call
      save.disabled = true;
      try {
        rec = await api.configureMusicService(rec.id, isSpotify ? { clientId: value.toLowerCase() } : { apiKey: value });
        actionsKey = "";
        paintInfo();
        paintActions();
        slot.replaceChildren(
          el(
            "p",
            { class: "notice ok", role: "status" },
            isSpotify ? "Client ID saved. Sign in again to connect." : "API key saved. A sync has started.",
          ),
        );
      } catch (err) {
        message(slot, "err", errText(err));
      } finally {
        save.disabled = false;
      }
    };
    save.addEventListener("click", submit);
    input.addEventListener("keydown", (e) => e.key === "Enter" && submit());
    cancel.addEventListener("click", () => {
      input.value = "";
      slot.replaceChildren();
    });
    slot.replaceChildren(
      el(
        "div",
        { class: "form-box" },
        el(
          "p",
          { class: "muted" },
          isSpotify
            ? "A new Client ID signs this account out of Spotify: you will have to press Sign in again afterwards. Plays already stored are kept."
            : "The new API key replaces the stored one. It is stored encrypted on this PC and only sent to Last.fm.",
        ),
        el(
          "div",
          { class: "toolbar" },
          field(isSpotify ? "New Client ID" : "New API key", `ms-config-${rec.id}`, input),
          save,
          cancel,
        ),
      ),
    );
    input.focus();
  }

  // ---- actions (repainted only when they change, and never over an open form)

  function paintActions() {
    const needsAttention = rec.state === "signed_out" || rec.state === "auth_failed" || !rec.signed_in;
    const key = `${rec.enabled}|${rec.signed_in}|${rec.syncing}|${needsAttention}`;
    if (key === actionsKey) return;
    actionsKey = key;

    const buttons = [];
    if (isSpotify) {
      const signIn = el("button", { type: "button", class: needsAttention ? "primary" : "" }, rec.signed_in ? "Sign in again" : "Sign in");
      signIn.addEventListener("click", spotifySignIn);
      buttons.push(signIn);
    }

    const test = el("button", { type: "button" }, "Test");
    test.disabled = !rec.signed_in;
    test.addEventListener("click", () =>
      run(test, "Testing…", async () => {
        const t = await api.testMusicService(rec.id);
        if (!t.ok) {
          message(slot, "err", `The test failed: ${t.error || "no answer"}`);
          return;
        }
        message(slot, "ok", `It works${t.account_name ? `: ${isSpotify ? "signed in as" : "profile"} ${t.account_name}` : ""}.`);
      }),
    );

    const sync = el("button", { type: "button" }, "Sync now");
    sync.disabled = !rec.enabled || !rec.signed_in || rec.syncing;
    sync.addEventListener("click", () =>
      run(sync, "Syncing…", async () => {
        rec = await api.musicServiceSyncNow(rec.id);
        actionsKey = "";
        paintInfo();
        paintActions();
        message(
          slot,
          rec.last_error ? "err" : "ok",
          rec.syncing
            ? "The sync is running; the result appears here in a moment."
            : rec.last_error
              ? `The sync finished with a problem: ${rec.last_error}`
              : `Synced: ${rec.counts.last_inserted} plays added.`,
        );
      }),
    );

    const toggle = el("button", { type: "button" }, rec.enabled ? "Switch off" : "Switch on");
    toggle.addEventListener("click", () =>
      run(toggle, "Working…", async () => {
        rec = await api.setMusicServiceEnabled(rec.id, !rec.enabled);
        actionsKey = "";
        paintInfo();
        paintActions();
      }),
    );

    const change = el(
      "button",
      { type: "button", class: !isSpotify && needsAttention ? "primary" : "" },
      isSpotify ? "Change Client ID" : "Change API key",
    );
    change.addEventListener("click", configureForm);

    const remove = el("button", { type: "button", class: "danger" }, "Remove…");
    remove.addEventListener("click", () => {
      stopSignIn();
      const cancel = el("button", { type: "button" }, "Cancel");
      const confirm = el("button", { type: "button", class: "danger" }, "Remove service");
      cancel.addEventListener("click", () => slot.replaceChildren());
      confirm.addEventListener("click", async () => {
        confirm.disabled = true;
        cancel.disabled = true;
        try {
          await api.removeMusicService(rec.id);
          await refreshAll(`Removed ${rec.display_name}. Its recorded plays were kept.`);
        } catch (err) {
          message(slot, "err", errText(err));
        }
      });
      slot.replaceChildren(
        el(
          "div",
          { class: "confirm-box", role: "alertdialog", "aria-label": "Confirm removing the music service" },
          el("p", { class: "empty-title" }, `Remove ${rec.display_name}?`),
          el(
            "p",
            {},
            `2LogIt stops reading from ${KIND_NAMES[rec.kind]} and deletes the stored ${isSpotify ? "sign-in" : "API key"} from this PC. ` +
              "Plays already recorded from it stay in your history; they are not deleted." +
              (isSpotify ? " To also withdraw the access on Spotify's side, remove 2LogIt under Apps in your Spotify account." : ""),
          ),
          el("div", { class: "toolbar" }, confirm, cancel),
        ),
      );
      cancel.focus();
    });

    buttons.push(test, sync, toggle, change, remove);
    actions.replaceChildren(...buttons);
  }

  paintInfo();
  paintActions();
  return {
    node: root,
    id: rec.id,
    update(next) {
      rec = next;
      paintInfo();
      paintActions();
    },
  };
}

// ------------------------------------------------------------------ add forms

function setupHelp(service, items) {
  return el("details", { class: "howto" },
    el("summary", {}, "Setup instructions"),
    el("ol", { class: "steps" }, items.map((text) => el("li", {}, text))),
    guideRow(service));
}

function addSpotifyForm(onAdded) {
  const clientId = el("input", { type: "text", autocomplete: "off", spellcheck: false, placeholder: "32 letters and digits" });
  const name = el("input", { type: "text", autocomplete: "off", placeholder: "optional" });
  const add = el("button", { type: "button", class: "primary" }, "Add Spotify");
  const msg = el("p", { role: "status", hidden: true });
  const show = (k, t) => {
    msg.className = `notice ${k}`;
    msg.textContent = t;
    msg.hidden = false;
  };
  const submit = async () => {
    const id = clientId.value.trim();
    if (!/^[0-9a-fA-F]{32}$/.test(id)) {
      show("err", "Enter the Client ID from your Spotify app: 32 letters and digits (0-9, a-f).");
      clientId.focus();
      return;
    }
    add.disabled = true;
    try {
      clientId.value = "";
      const rec = await api.addMusicService("spotify", { clientId: id.toLowerCase(), displayName: name.value.trim() });
      name.value = "";
      msg.hidden = true;
      await onAdded(rec);
    } catch (err) {
      show("err", errText(err));
    } finally {
      add.disabled = false;
    }
  };
  add.addEventListener("click", submit);
  clientId.addEventListener("keydown", (e) => e.key === "Enter" && submit());
  return el(
    "div",
    { class: "form-box" },
    el("h3", {}, "Add Spotify (live)"),
    el("p", { class: "muted" }, "Requires a Spotify developer app owned by a Premium account."),
    setupHelp("spotify", [
      "Open developer.spotify.com/dashboard, sign in with your Spotify account and choose Create app.",
      "Give it any name and description (for example \"2LogIt\").",
      "Under Redirect URIs, add exactly the address below, including :47821, and choose Web API if it asks which API you use.",
      "Save, open the app's settings and copy the Client ID into the box below. You do not need the Client secret; never paste it anywhere.",
      "If the Spotify account you listen with is not the one that owns the app, add it under User Management (name and e-mail address).",
      "Press Add Spotify, then Sign in on the new card and approve the access in your browser.",
    ]),
    el("p", { class: "muted" }, "Redirect URI to register:"),
    copyRow(SPOTIFY_REDIRECT_URI),
    el(
      "div",
      { class: "toolbar" },
      field("Client ID", "ms-spotify-client-id", clientId, "grow"),
      field("Name", "ms-spotify-name", name),
      add,
    ),
    msg,
  );
}

function addLastfmForm(onAdded) {
  const username = el("input", { type: "text", autocomplete: "off", spellcheck: false });
  const apiKey = el("input", { type: "password", autocomplete: "off" });
  const name = el("input", { type: "text", autocomplete: "off", placeholder: "optional" });
  const add = el("button", { type: "button", class: "primary" }, "Add Last.fm");
  const msg = el("p", { role: "status", hidden: true });
  const show = (k, t) => {
    msg.className = `notice ${k}`;
    msg.textContent = t;
    msg.hidden = false;
  };
  const submit = async () => {
    const user = username.value.trim();
    const key = apiKey.value.trim();
    if (!/^[A-Za-z0-9_.-]{2,64}$/.test(user)) {
      show("err", "Enter your Last.fm user name (the name in your profile address; letters, digits, _ . -).");
      username.focus();
      return;
    }
    if (key === "") {
      show("err", "Enter your Last.fm API key.");
      apiKey.focus();
      return;
    }
    apiKey.value = ""; // never kept longer than the call
    add.disabled = true;
    try {
      const rec = await api.addMusicService("lastfm", { username: user, apiKey: key, displayName: name.value.trim() });
      username.value = "";
      name.value = "";
      msg.hidden = true;
      await onAdded(rec);
    } catch (err) {
      show("err", errText(err));
    } finally {
      add.disabled = false;
    }
  };
  add.addEventListener("click", submit);
  apiKey.addEventListener("keydown", (e) => e.key === "Enter" && submit());
  return el(
    "div",
    { class: "form-box" },
    el("h3", {}, "Add Last.fm"),
    el("p", { class: "muted" }, "Connect your player to Last.fm first. Spotify Premium is optional."),
    setupHelp("lastfm", [
      "Create a free Last.fm account and connect Spotify or your other players to it, so your plays are scrobbled.",
      "While signed in to Last.fm, open last.fm/api/account/create and create an API account (any application name and description; callback URL and homepage can stay empty).",
      "Copy the API key (not the shared secret) into the box below, with your Last.fm user name.",
      "In your Last.fm privacy settings, do not hide your recent listening.",
    ]),
    el(
      "div",
      { class: "toolbar" },
      field("Last.fm user name", "ms-lastfm-user", username),
      field("API key", "ms-lastfm-key", apiKey, "grow"),
      field("Name", "ms-lastfm-name", name),
      add,
    ),
    msg,
    lastfmCredit(),
  );
}

// ------------------------------------------------------------------ the block

/** The "Music services" block. `first` is the initial list or `error` the reason it failed. */
export function musicServicesBlock(first, error) {
  const list = el("div", {});
  const note = el("div", {});
  const formSlot = el("div", {});
  const root = el(
    "div",
    { class: "settings-block wide" },
    el("h3", {}, "Music services"),
    el(
      "p",
      { class: "muted" },
      "Import listening history from other devices. Spotify requires Premium. Last.fm works with any player that sends it plays. " +
        "If both report the same play, 2LogIt keeps Spotify’s copy. Credentials are encrypted on this PC and sent only to their service.",
    ),
    lastfmCredit(),
    note,
    list,
  );
  let cards = [];

  function paint(records) {
    const ids = records.map((r) => r.id).join(",");
    if (list.firstChild && ids === cards.map((c) => c.id).join(",")) {
      records.forEach((r, i) => cards[i].update(r));
      return;
    }
    cards = records.map((r) => serviceCard(r, refresh));
    list.replaceChildren(...(cards.length ? cards.map((c) => c.node) : [el("p", { class: "muted" }, "No music services added yet.")]));
  }

  async function refresh(okText) {
    try {
      paint(asList(await api.musicServices()));
      if (okText) message(note, "ok", okText);
      else if (note.firstChild && note.firstChild.classList.contains("err")) note.replaceChildren();
    } catch (err) {
      message(note, "err", `Could not read the music services: ${errText(err)}`);
    }
  }

  if (error) message(note, "err", `Could not read the music services: ${errText(error)}`);
  else paint(asList(first));

  const showForm = (make) => {
    formSlot.replaceChildren(make);
  };
  const spotifyBtn = el("button", { type: "button" }, "Add Spotify…");
  const lastfmBtn = el("button", { type: "button" }, "Add Last.fm…");
  spotifyBtn.addEventListener("click", () =>
    showForm(
      addSpotifyForm(async (rec) => {
        formSlot.replaceChildren();
        await refresh(`Added ${rec.display_name}. Press Sign in on its card to connect your Spotify account.`);
      }),
    ),
  );
  lastfmBtn.addEventListener("click", () =>
    showForm(
      addLastfmForm(async (rec) => {
        formSlot.replaceChildren();
        await refresh(`Added ${rec.display_name}. The first sync has started; reading a long history takes a while.`);
      }),
    ),
  );
  root.append(el("div", { class: "toolbar" }, spotifyBtn, lastfmBtn), formSlot);
  pollWhileConnected(root, () => refresh());
  return root;
}
