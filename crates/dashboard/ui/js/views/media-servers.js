// Settings > Media connections: Jellyfin, Plex and Stremio.
// Each block repaints only its status part while polling, so a form the user
// is typing into is never replaced. Polling stops when the block leaves the page.
import { api, describeError } from "../api.js";
import { badge, el, keyValues, select } from "../dom.js";
import { formatTime } from "../format.js";

export const STATUS_REFRESH_MS = 5000;
const PLEX_POLL_MS = 2000;

const KIND_NAMES = { jellyfin: "Jellyfin", plex: "Plex" };
const CONNECTION = {
  off: ["Off", ""],
  signed_out: ["Signed out", "warn"],
  connecting: ["Connecting", "info"],
  connected: ["Connected", "ok"],
  auth_failed: ["Sign-in failed", "warn"],
  error: ["Error", "warn"],
};
const HISTORY = {
  unknown: ["Not checked yet", ""],
  available: ["Available", "ok"],
  unavailable: ["Not available", "warn"],
};
const SYNC = { never: ["Never synced", ""], ok: ["OK", "ok"], error: ["Failed", "warn"], guard: ["On hold", "warn"] };

export const errText = (err) => {
  const d = describeError(err);
  return `${d.title}: ${d.text}`;
};
// The commands return a plain array of records (older notes say {items}).
export const asList = (res) => (Array.isArray(res) ? res : (res && res.items) || []);
const count = (n, one) => `${n} ${n === 1 ? one : one + "s"}`;
export const when = (ms) => (ms === null || ms === undefined ? "never" : formatTime(ms));

/** Runs `tick` every STATUS_REFRESH_MS while `node` is on the page and visible. */
export function pollWhileConnected(node, tick) {
  let busy = false;
  const timer = setInterval(async () => {
    if (!node.isConnected) {
      clearInterval(timer);
      return;
    }
    if (document.hidden || busy) return;
    busy = true;
    try {
      await tick();
    } finally {
      busy = false;
    }
  }, STATUS_REFRESH_MS);
}

export function message(slot, kind, text) {
  slot.replaceChildren(el("p", { class: `notice ${kind}`, role: "status" }, text));
}

// ------------------------------------------------------------------ servers

function serverCard(initial, refreshAll) {
  let rec = initial;
  const info = el("div", {});
  const actions = el("div", { class: "toolbar" });
  const slot = el("div", {}); // forms, confirmations, results
  const root = el("section", { class: "server-card", "aria-label": initial.display_name }, info, actions, slot);
  let actionsKey = "";
  let plexTimer = null;

  const stopPlex = () => {
    if (plexTimer) clearInterval(plexTimer);
    plexTimer = null;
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
    const [connText, connKind] = CONNECTION[rec.connection] || [rec.connection, ""];
    const c = rec.counts;
    const [histText, histKind] = HISTORY[rec.history] || [rec.history, ""];
    const [syncText, syncKind] = SYNC[rec.sync_status] || [rec.sync_status, ""];
    const parts = [
      el(
        "div",
        { class: "cand-head" },
        el("strong", {}, rec.display_name),
        el("span", { class: "badges" }, [
          badge(KIND_NAMES[rec.kind] || rec.kind, "info"),
          badge(connText, connKind),
          rec.playing_now > 0 ? badge(`playing now: ${rec.playing_now}`, "ok") : null,
          rec.enabled ? null : badge("switched off", ""),
        ]),
      ),
      keyValues([
        ["Address", rec.base_url],
        ["Signed in as", rec.signed_in ? rec.user_name || "(unnamed account)" : "not signed in"],
        ["History", el("span", {}, badge(histText, histKind), rec.history_message ? ` ${rec.history_message}` : "")],
        [
          "Last sync",
          el(
            "span",
            {},
            rec.syncing ? badge("syncing", "info") : badge(syncText, syncKind),
            ` ${when(rec.last_sync_success_utc_ms)}`,
            rec.last_sync_attempt_utc_ms !== rec.last_sync_success_utc_ms && rec.last_sync_attempt_utc_ms !== null
              ? ` (last attempt ${when(rec.last_sync_attempt_utc_ms)})`
              : "",
          ),
        ],
        [
          "Plays",
          `${c.imported} imported, ${c.hidden} hidden` +
            (c.last_inserted || c.last_hidden || c.last_unhidden
              ? `; last sync: ${c.last_inserted} added, ${c.last_hidden} hidden, ${c.last_unhidden} shown again`
              : "") +
            (c.last_skipped_live ? `, ${c.last_skipped_live} already recorded live` : "") +
            (c.last_skipped_invalid ? `, ${c.last_skipped_invalid} skipped (unknown length)` : ""),
        ],
      ]),
    ];
    if (rec.last_error && rec.connection !== "connected") {
      parts.push(el("p", { class: "warn-text", role: "alert" }, `Connection problem: ${rec.last_error}`));
    }
    if (rec.last_sync_error) parts.push(el("p", { class: "warn-text", role: "alert" }, `The last sync failed: ${rec.last_sync_error}`));
    if (rec.pending_guard_warning) parts.push(guardWarning());
    info.replaceChildren(...parts);
  }

  function guardWarning() {
    const confirmSlot = el("div", {});
    const accept = el("button", { type: "button", class: "danger" }, "Accept changes…");
    accept.addEventListener("click", () => {
      const cancel = el("button", { type: "button" }, "Cancel");
      const confirm = el("button", { type: "button", class: "danger" }, "Accept changes");
      cancel.addEventListener("click", () => confirmSlot.replaceChildren());
      confirm.addEventListener("click", async () => {
        confirm.disabled = true;
        cancel.disabled = true;
        try {
          rec = await api.mediaServerAcceptChanges(rec.id);
          paintInfo();
          message(
            slot,
            rec.pending_guard_warning ? "err" : "ok",
            rec.pending_guard_warning ? "The changes could not be applied yet; try again in a moment." : "The changes were applied.",
          );
        } catch (err) {
          message(slot, "err", errText(err));
          confirmSlot.replaceChildren();
        }
      });
      confirmSlot.replaceChildren(
        el(
          "div",
          { class: "confirm-box", role: "alertdialog", "aria-label": "Confirm accepting the server changes" },
          el("p", { class: "empty-title" }, "Apply the changes from this server?"),
          el(
            "p",
            {},
            "Plays that the server no longer reports will be hidden from your media history. " +
              "Only accept this if you meant to change, reset or replace the server.",
          ),
          el("div", { class: "toolbar" }, confirm, cancel),
        ),
      );
      cancel.focus();
    });
    return el(
      "div",
      {},
      el(
        "div",
        { class: "confirm-box", role: "alert" },
        el("p", { class: "empty-title" }, "A sync from this server is on hold"),
        el(
          "p",
          {},
          "The last sync would have hidden many of your imported plays, or the server looks replaced " +
            "(for example reinstalled or restored from an older copy). Nothing has been changed. " +
            "Check the server first; if the change is expected, accept it.",
        ),
        el("p", { class: "muted" }, rec.pending_guard_warning),
        el("div", { class: "toolbar" }, accept),
      ),
      confirmSlot,
    );
  }

  // ---- sign-in forms

  function jellyfinForm() {
    const user = el("input", { type: "text", id: `jf-user-${rec.id}`, autocomplete: "off", spellcheck: false });
    const pass = el("input", { type: "password", id: `jf-pass-${rec.id}`, autocomplete: "off" });
    const go = el("button", { type: "button", class: "primary" }, "Sign in");
    const cancel = el("button", { type: "button" }, "Cancel");
    const submit = async () => {
      const username = user.value.trim();
      if (username === "" || pass.value === "") {
        message(slot, "err", "Enter the user name and password.");
        return;
      }
      const password = pass.value;
      pass.value = ""; // never kept longer than the call
      go.disabled = true;
      try {
        rec = await api.jellyfinSignIn(rec.id, username, password);
        user.value = "";
        slot.replaceChildren(el("p", { class: "notice ok", role: "status" }, `Signed in to ${rec.display_name}.`));
        paintInfo();
        paintActions();
      } catch (err) {
        pass.value = "";
        message(slot, "err", errText(err));
      } finally {
        go.disabled = false;
      }
    };
    go.addEventListener("click", submit);
    pass.addEventListener("keydown", (e) => e.key === "Enter" && submit());
    cancel.addEventListener("click", () => {
      pass.value = "";
      slot.replaceChildren();
    });
    slot.replaceChildren(
      el(
        "div",
        { class: "form-box" },
        el("p", { class: "muted" }, "Your password is sent only to this server and is not stored; 2LogIt keeps the access key it returns, encrypted."),
        el(
          "div",
          { class: "toolbar" },
          el("label", { class: "field", for: user.id }, el("span", { class: "muted" }, "User name"), user),
          el("label", { class: "field", for: pass.id }, el("span", { class: "muted" }, "Password"), pass),
          go,
          cancel,
        ),
        el("p", { class: "muted" }, "Past history needs the Playback Reporting plugin and an admin account; otherwise tracking starts now."),
      ),
    );
    user.focus();
  }

  function plexForm() {
    const status = el("div", {});
    const start = el("button", { type: "button", class: "primary" }, "Sign in with Plex");
    const paste = el("button", { type: "button" }, "Paste a token instead");
    const cancelPin = () => {
      stopPlex();
      slot.replaceChildren();
    };

    const begin = async () => {
      stopPlex();
      let pin;
      try {
        pin = await api.plexPinStart(rec.id);
      } catch (err) {
        status.replaceChildren(el("p", { class: "notice err", role: "alert" }, errText(err)));
        return;
      }
      const countdown = el("span", {});
      const cancel = el("button", { type: "button" }, "Cancel");
      cancel.addEventListener("click", cancelPin);
      status.replaceChildren(
        el(
          "div",
          { class: "form-box" },
          el("p", {}, "A plex.tv page opened in your browser. Confirm the sign-in there; if it asks for a code, enter:"),
          el("p", { class: "pin-code mono", "aria-label": "Plex code" }, pin.code),
          el("p", { class: "muted", role: "status" }, "Waiting for you to confirm… expires in ", countdown),
          el("div", { class: "toolbar" }, cancel),
        ),
      );
      let ticks = 0;
      let inFlight = false;
      const paintCountdown = () => {
        const left = Math.max(0, Math.round((pin.expires_utc_ms - Date.now()) / 1000));
        countdown.textContent = `${Math.floor(left / 60)}:${String(left % 60).padStart(2, "0")}`;
      };
      paintCountdown();
      plexTimer = setInterval(async () => {
        if (!status.isConnected) {
          stopPlex();
          return;
        }
        paintCountdown();
        ticks += 1;
        if (ticks % (PLEX_POLL_MS / 1000) !== 0 || inFlight) return;
        inFlight = true;
        try {
          const res = await api.plexPinPoll(rec.id, pin.pin_id);
          if (!plexTimer || res.state === "waiting") return;
          stopPlex();
          if (res.state === "granted") {
            if (res.server) rec = res.server;
            slot.replaceChildren(el("p", { class: "notice ok", role: "status" }, `Signed in to ${rec.display_name}.`));
            paintInfo();
            paintActions();
          } else if (res.state === "expired") {
            const again = el("button", { type: "button", class: "primary" }, "Try again");
            again.addEventListener("click", begin);
            status.replaceChildren(
              el("p", { class: "notice err", role: "alert" }, "The code expired before the sign-in was confirmed."),
              el("div", { class: "toolbar" }, again),
            );
          } else {
            status.replaceChildren(
              el("p", { class: "notice err", role: "alert" }, `Sign-in failed: ${res.message || "plex.tv did not accept the sign-in."}`),
            );
          }
        } catch (err) {
          stopPlex();
          status.replaceChildren(el("p", { class: "notice err", role: "alert" }, errText(err)));
        } finally {
          inFlight = false;
        }
      }, 1000);
    };
    start.addEventListener("click", begin);

    const tokenForm = () => {
      stopPlex();
      const token = el("input", { type: "password", id: `plex-token-${rec.id}`, autocomplete: "off" });
      const save = el("button", { type: "button", class: "primary" }, "Save token");
      const cancel = el("button", { type: "button" }, "Cancel");
      save.addEventListener("click", async () => {
        const value = token.value.trim();
        if (value === "") {
          message(status, "err", "Paste the token first.");
          return;
        }
        token.value = ""; // never kept longer than the call
        save.disabled = true;
        try {
          rec = await api.plexSetToken(rec.id, value);
          slot.replaceChildren(el("p", { class: "notice ok", role: "status" }, `Signed in to ${rec.display_name}.`));
          paintInfo();
          paintActions();
        } catch (err) {
          message(status, "err", errText(err));
        } finally {
          save.disabled = false;
        }
      });
      cancel.addEventListener("click", () => {
        token.value = "";
        slot.replaceChildren();
      });
      status.replaceChildren(
        el(
          "div",
          { class: "toolbar" },
          el("label", { class: "field", for: token.id }, el("span", { class: "muted" }, "Plex token"), token),
          save,
          cancel,
        ),
      );
      token.focus();
    };
    paste.addEventListener("click", tokenForm);

    slot.replaceChildren(
      el(
        "div",
        { class: "form-box" },
        el("p", { class: "muted" }, "Signing in is the only time 2LogIt contacts plex.tv. Afterwards it talks only to your own server."),
        el("div", { class: "toolbar" }, start, paste),
        status,
      ),
    );
  }

  // ---- actions (repainted only when they change, and never over an open form)

  function paintActions() {
    const refused = rec.connection === "auth_failed";
    const key = `${rec.enabled}|${rec.signed_in}|${rec.syncing}|${refused}`;
    if (key === actionsKey) return;
    actionsKey = key;

    // A refused token is kept for a retry (signed_in stays true), so offer sign-in prominently then too.
    const signIn = el(
      "button",
      { type: "button", class: rec.signed_in && !refused ? "" : "primary" },
      rec.signed_in ? "Sign in again" : "Sign in",
    );
    signIn.addEventListener("click", () => (rec.kind === "jellyfin" ? jellyfinForm() : plexForm()));

    const test = el("button", { type: "button" }, "Test");
    test.addEventListener("click", () =>
      run(test, "Testing…", async () => {
        const t = await api.testMediaServer(rec.id);
        if (!t.reachable) {
          message(slot, "err", `Not reachable: ${t.error || "no answer"}`);
          return;
        }
        message(
          slot,
          "ok",
          `Reachable: ${t.server_name || KIND_NAMES[rec.kind]}${t.version ? ` ${t.version}` : ""}, ` +
            (t.tls ? "encrypted connection (https)." : "plain http connection (your local network)."),
        );
      }),
    );

    const sync = el("button", { type: "button" }, "Sync now");
    sync.disabled = !rec.enabled || !rec.signed_in || rec.syncing;
    sync.addEventListener("click", () =>
      run(sync, "Syncing…", async () => {
        rec = await api.mediaServerSyncNow(rec.id);
        paintInfo();
        message(
          slot,
          rec.last_sync_error || rec.pending_guard_warning ? "err" : "ok",
          rec.syncing
            ? "The sync is still running; the result appears here in a moment."
            : rec.last_sync_error
              ? `The sync finished with an error: ${rec.last_sync_error}`
              : rec.pending_guard_warning
                ? "The sync was held back; see the warning above."
                : `Synced: ${rec.counts.last_inserted} plays added, ${rec.counts.last_hidden} hidden, ${rec.counts.last_unhidden} shown again.`,
        );
      }),
    );

    const toggle = el("button", { type: "button" }, rec.enabled ? "Switch off" : "Switch on");
    toggle.addEventListener("click", () =>
      run(toggle, "Working…", async () => {
        rec = await api.setMediaServerEnabled(rec.id, !rec.enabled);
        actionsKey = "";
        paintInfo();
        paintActions();
      }),
    );

    const remove = el("button", { type: "button", class: "danger" }, "Remove…");
    remove.addEventListener("click", () => {
      const cancel = el("button", { type: "button" }, "Cancel");
      const confirm = el("button", { type: "button", class: "danger" }, "Remove server");
      cancel.addEventListener("click", () => slot.replaceChildren());
      confirm.addEventListener("click", async () => {
        confirm.disabled = true;
        cancel.disabled = true;
        try {
          await api.removeMediaServer(rec.id);
          stopPlex();
          await refreshAll(`Removed ${rec.display_name}. Its recorded playback was kept.`);
        } catch (err) {
          message(slot, "err", errText(err));
        }
      });
      slot.replaceChildren(
        el(
          "div",
          { class: "confirm-box", role: "alertdialog", "aria-label": "Confirm removing the server" },
          el("p", { class: "empty-title" }, `Remove ${rec.display_name}?`),
          el(
            "p",
            {},
            "2LogIt stops tracking this server and forgets its access key. Playback already recorded from it is kept " +
              "in your history; it is not deleted.",
          ),
          el("div", { class: "toolbar" }, confirm, cancel),
        ),
      );
      cancel.focus();
    });

    actions.replaceChildren(signIn, test, sync, toggle, remove);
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

function addServerForm(onAdded) {
  const kind = select([["jellyfin", "Jellyfin"], ["plex", "Plex"]], "jellyfin");
  const address = el("input", {
    type: "text",
    id: "server-address",
    placeholder: "http://192.168.1.50:8096",
    autocomplete: "off",
    spellcheck: false,
  });
  const name = el("input", { type: "text", id: "server-name", placeholder: "optional", autocomplete: "off" });
  const add = el("button", { type: "button", class: "primary" }, "Add server");
  const msg = el("p", { role: "status", hidden: true });
  const show = (k, t) => {
    msg.className = `notice ${k}`;
    msg.textContent = t;
    msg.hidden = false;
  };
  const submit = async () => {
    if (address.value.trim() === "") {
      show("err", "Enter the server's address.");
      address.focus();
      return;
    }
    add.disabled = true;
    try {
      const rec = await api.addMediaServer(kind.value, address.value.trim(), name.value.trim());
      address.value = "";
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
  address.addEventListener("keydown", (e) => e.key === "Enter" && submit());
  kind.addEventListener("change", () => {
    address.placeholder = kind.value === "plex" ? "http://192.168.1.50:32400" : "http://192.168.1.50:8096";
  });
  return el(
    "details",
    { class: "howto" },
    el("summary", {}, "Add a server"),
    el(
      "div",
      { class: "toolbar" },
      el("label", { class: "field", for: "server-kind" }, el("span", { class: "muted" }, "Kind"), Object.assign(kind, { id: "server-kind" })),
      el("label", { class: "field grow", for: "server-address" }, el("span", { class: "muted" }, "Address"), address),
      el("label", { class: "field", for: "server-name" }, el("span", { class: "muted" }, "Name"), name),
      add,
    ),
    el("p", { class: "muted" }, "Use http only for a server on your own network (a private address); anywhere else it must be https. Nothing is contacted until you sign in or press Test."),
    msg,
  );
}

/** The "Media servers" block. `first` is the initial list or `error` the reason it failed. */
export function mediaServersBlock(first, error) {
  const list = el("div", {});
  const note = el("div", {});
  const root = el(
    "div",
    { class: "settings-block wide" },
    el("h3", {}, "Media servers"),
    el(
      "p",
      { class: "muted" },
      "Connect Jellyfin or Plex to record playback. Server keys are encrypted on this PC and sent only to your server.",
    ),
    el("details", { class: "howto" }, el("summary", {}, "How playback history works"),
      el("p", { class: "muted" }, "Jellyfin needs the Playback Reporting plugin and an admin account to import past history. Plex history uses estimated durations. Plex sign-in opens plex.tv.")),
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
    cards = records.map((r) => serverCard(r, refresh));
    list.replaceChildren(...(cards.length ? cards.map((c) => c.node) : [el("p", { class: "muted" }, "No media servers added yet.")]));
  }

  async function refresh(okText) {
    try {
      paint(asList(await api.mediaServers()));
      if (okText) message(note, "ok", okText);
      else if (note.firstChild && note.firstChild.classList.contains("err")) note.replaceChildren();
    } catch (err) {
      message(note, "err", `Could not read the servers: ${errText(err)}`);
    }
  }

  if (error) message(note, "err", `Could not read the servers: ${errText(error)}`);
  else paint(asList(first));

  root.append(
    addServerForm(async (rec) => {
      await refresh(`Added ${rec.display_name}. Sign in to start tracking it.`);
    }),
  );
  pollWhileConnected(root, () => refresh());
  return root;
}

// ------------------------------------------------------------------ Stremio

export function stremioBlock(first, firstStatus, error) {
  const root = el("div", { class: "settings-block wide" }, el("h3", {}, "Stremio"));
  if (error) {
    root.append(el("p", { class: "warn-text", role: "alert" }, `Could not read the Stremio settings: ${errText(error)}`));
    return root;
  }
  let current = { ...first };
  const msg = el("p", { role: "status", hidden: true });
  const show = (kind, text) => {
    msg.className = `notice ${kind}`;
    msg.textContent = text;
    msg.hidden = false;
  };
  const statusBox = el("div", {});
  const save = async (next, okText, revert) => {
    try {
      current = await api.setStremioSettings(next);
      show("ok", okText);
      await refreshStatus();
    } catch (err) {
      if (revert) revert();
      show("err", errText(err));
    }
  };

  const enable = el("input", { type: "checkbox", id: "stremio-enable", checked: current.enabled });
  enable.addEventListener("change", async () => {
    enable.disabled = true;
    await save({ ...current, enabled: enable.checked }, enable.checked ? "The Stremio addon is on." : "The Stremio addon is off.", () => {
      enable.checked = !enable.checked;
    });
    enable.disabled = false;
  });
  const cinemeta = el("input", { type: "checkbox", id: "stremio-cinemeta", checked: current.cinemeta });
  cinemeta.addEventListener("change", async () => {
    cinemeta.disabled = true;
    await save({ ...current, cinemeta: cinemeta.checked }, cinemeta.checked ? "Cinemeta look-ups are on." : "Cinemeta look-ups are off.", () => {
      cinemeta.checked = !cinemeta.checked;
    });
    cinemeta.disabled = false;
  });

  const calendar = el("input", { type: "checkbox", id: "stremio-calendar", checked: Boolean(current.calendar) });
  calendar.addEventListener("change", async () => {
    calendar.disabled = true;
    await save({ ...current, calendar: calendar.checked }, calendar.checked ? "Next episodes from your Stremio calendar are on." : "Next episodes are off. What was received is deleted.", () => {
      calendar.checked = !calendar.checked;
    });
    calendar.disabled = false;
  });

  // One button, like the browser extension's: turns the add-on on when needed, then
  // Stremio opens and asks whether to install it. The address is the engine's own.
  const add = el("button", { type: "button", class: "primary", id: "stremio-add" }, "Add to Stremio");
  add.addEventListener("click", async () => {
    add.disabled = true;
    try {
      if (!current.enabled) {
        current = await api.setStremioSettings({ ...current, enabled: true });
        enable.checked = current.enabled;
        await refreshStatus();
      }
      await api.addToStremio();
      show("ok", "Stremio is opening. Confirm with “Install” in Stremio.");
    } catch (err) {
      show("err", errText(err));
    }
    add.disabled = false;
  });

  const port = el("input", {
    type: "number",
    id: "stremio-port",
    min: 1024,
    max: 65535,
    step: 1,
    value: current.port,
    "aria-describedby": "stremio-port-error",
  });
  const portError = el("p", { id: "stremio-port-error", class: "field-error", role: "alert", hidden: true });
  const savePort = el("button", { type: "button", class: "primary" }, "Save port");
  const checkPort = () => {
    const raw = port.value.trim();
    const n = Number(raw);
    const ok = raw !== "" && Number.isInteger(n) && n >= 1024 && n <= 65535;
    portError.textContent = ok ? "" : "Enter a whole number from 1024 to 65535.";
    portError.hidden = ok;
    port.setAttribute("aria-invalid", ok ? "false" : "true");
    return ok ? n : null;
  };
  port.addEventListener("input", checkPort);
  savePort.addEventListener("click", async () => {
    const n = checkPort();
    if (n === null) {
      port.focus();
      return;
    }
    savePort.disabled = true;
    await save({ ...current, port: n }, `The Stremio addon port is now ${n}.`);
    savePort.disabled = false;
  });

  async function copy(text, button) {
    try {
      await navigator.clipboard.writeText(text);
      show("ok", "Address copied.");
    } catch {
      show("err", "Could not copy; select the address and copy it by hand.");
    }
    button.focus();
  }

  // The address and its copy button stay in place while the status is repainted.
  const addonUrl = el("code", { class: "mono", id: "stremio-addon-url" });
  const copyBtn = el("button", { type: "button" }, "Copy");
  copyBtn.addEventListener("click", () => copy(addonUrl.textContent, copyBtn));
  const byHand = el("details", { class: "howto", hidden: true }, el("summary", {}, "Add it by hand instead"),
    el("div", { class: "toolbar addon-url" }, addonUrl, copyBtn),
    el("ol", { class: "steps" },
      el("li", {}, "Open Stremio and go to Add-ons."),
      el("li", {}, "Paste the address above into the search / add-on URL box at the top."),
      el("li", {}, "Press Install and confirm.")),
    el("p", { class: "muted" }, "2LogIt only listens on this PC (127.0.0.1), so the addon works with Stremio on this PC."));
  const calendarBox = el("p", { class: "muted", id: "stremio-calendar-status", role: "status" });

  function paintStatus(s) {
    const parts = [];
    byHand.hidden = !(current.enabled && s.addon_url);
    if (s.addon_url) addonUrl.textContent = s.addon_url;
    if (current.calendar) {
      calendarBox.textContent = !current.enabled ? "The addon is off, so no calendar is received."
        : s.calendar_received_utc_ms ? `${count(s.calendar_shows, "show")} received from your Stremio calendar, last on ${when(s.calendar_received_utc_ms)}.`
        : "Nothing received yet. Open the calendar in Stremio.";
    }
    calendarBox.hidden = !current.calendar;
    if (!current.enabled) {
      parts.push(el("p", { class: "muted" }, "The addon is off. Press Add to Stremio to turn it on and install it."));
    } else {
      const bits = [
        ["Listener", badge(s.listening ? "Listening" : "Not listening", s.listening ? "ok" : "warn")],
        ["Events received", s.events_received],
        ["Events rejected", s.events_rejected],
        ["Last event", when(s.last_event_utc_ms)],
      ];
      parts.push(keyValues(bits));
      if (s.error) parts.push(el("p", { class: "warn-text", role: "alert" }, `The addon could not start: ${s.error}`));
    }
    statusBox.replaceChildren(...parts);
  }

  async function refreshStatus() {
    try {
      paintStatus(await api.stremioStatus());
    } catch (err) {
      statusBox.replaceChildren(el("p", { class: "warn-text", role: "alert" }, `Could not read the Stremio status: ${errText(err)}`));
    }
  }

  root.append(
    el(
      "p",
      { class: "muted" },
      "Stremio can report what you watch to 2LogIt through a small local addon. Press the button and Stremio asks whether to install it.",
    ),
    el("div", { class: "toolbar" }, add),
    msg,
    el("div", { class: "settings-block" }, el("label", { class: "field check switch", for: "stremio-enable" }, enable, el("span", {}, "Record what I watch in Stremio"))),
    statusBox,
    byHand,
    el("details", { class: "howto" }, el("summary", {}, "Addon port"),
      el("div", { class: "toolbar" },
        el("label", { class: "field", for: "stremio-port" }, el("span", { class: "muted" }, "Port (1024–65535)"), port),
        savePort),
      portError),
    el(
      "div",
      { class: "settings-block" },
      el("label", { class: "field check switch", for: "stremio-calendar" }, calendar, el("span", {}, "Show next episodes from my Stremio calendar")),
      el(
        "p",
        { class: "muted" },
        "The ids of these shows go to Stremio's catalog (Cinemeta) to get their dates. If you added the addon before this version, press Add to Stremio once more. The list refreshes when the calendar is opened in Stremio.",
      ),
      calendarBox,
    ),
    el(
      "div",
      { class: "settings-block" },
      el("label", { class: "field check switch", for: "stremio-cinemeta" }, cinemeta, el("span", {}, "Look up names with Cinemeta")),
      el(
        "p",
        { class: "muted" },
        "Look up names through Stremio's Cinemeta service. Only the IMDb id is sent. Without it, items show their id until you rename them.",
      ),
    ),
  );
  if (firstStatus) paintStatus(firstStatus);
  else refreshStatus();
  pollWhileConnected(root, refreshStatus);
  return root;
}
