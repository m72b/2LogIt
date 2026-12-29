import { api, describeError } from "../api.js";
import { badge, el, keyValues } from "../dom.js";
import { startEngineButton } from "../engine-controls.js";
import { formatTime } from "../format.js";
import { onPauseChange, pauseControls } from "../pause.js";
import { mountView } from "../view.js";
import { cleanupSection } from "./cleanup.js";
import { importsBlock } from "./imports.js";
import { mediaServersBlock, stremioBlock } from "./media-servers.js";
import { musicServicesBlock } from "./music-services.js";
import { onlineArtworkSection } from "./online-artwork.js";
import { traktBlock } from "./trakt.js";
import { updatesSection } from "./updates.js";
import { websitesBlock } from "./websites.js";

const AUTOSTART_TEXT = {
  disabled_by_windows:
    "Windows has disabled this startup entry. Turn it on here to enable it again.",
  stale: "Windows is set to start a different copy of 2LogIt.",
};

const categories = [
  ["general", "General"],
  ["games", "Games"],
  ["media", "Media"],
  ["music", "Music services"],
  ["servers", "Media connections"],
  ["websites", "Websites"],
  ["imports", "File imports"],
];
let category = "general";

/** The next time Settings opens, it shows General. */
export function openGeneralSettings() {
  category = "general";
}

async function readSettings(load) {
  try {
    return [await load(), null];
  } catch (error) {
    return [null, error];
  }
}

function diagnostics(title, content) {
  return el("details", { class: "howto settings-details" }, el("summary", {}, title), content);
}

export function settings(container, technicalViews, openView) {
  // One-shot message shown after an action (the view reloads after each one).
  let notice = null;
  let view = null;

  const reload = (message) => {
    notice = message || null;
    view.reload();
  };
  const fail = (err) => reload({ kind: "err", text: (({ title, text }) => `${title}: ${text}`)(describeError(err)) });

  function autostartSection(info) {
    const registered = info.state === "on" || info.state === "stale";
    const toggle = el("input", { type: "checkbox", id: "autostart-switch", checked: registered });
    toggle.disabled = !info.engine_found && info.state === "off";
    toggle.addEventListener("change", async () => {
      toggle.disabled = true;
      try {
        await api.setAutostart(toggle.checked);
        reload({ kind: "ok", text: toggle.checked ? "Start-up is on." : "Start-up is off." });
      } catch (err) {
        fail(err);
      }
    });

    const status = AUTOSTART_TEXT[info.state];
    const parts = [
      el("h2", {}, "Start-up"),
      el("label", { class: "field check switch", for: "autostart-switch" }, toggle, el("span", {}, "Start 2LogIt when I sign in")),
    ];
    if (status) parts.push(el("p", { class: "muted" }, status));

    if (info.state === "stale") {
      const fix = el("button", { type: "button", class: "primary" }, "Fix");
      fix.addEventListener("click", async () => {
        fix.disabled = true;
        try {
          await api.fixAutostartPath();
          reload({ kind: "ok", text: "The start-up entry now points to this app's engine." });
        } catch (err) {
          fail(err);
        }
      });
      parts.push(
        diagnostics("Startup paths", keyValues([
          ["Registered", info.stored_command],
          ["Should be", info.expected_command],
        ])),
        el("div", { class: "toolbar" }, fix),
      );
    }
    if (!info.engine_found) {
      parts.push(
        el(
          "p",
          { class: "warn-text", role: "alert" },
          `Engine program not found: 2logit-engine.exe must be in the same folder as the dashboard (${info.engine_path}).`,
        ),
      );
    }
    return parts;
  }

  function idleSection(status, current, currentError) {
    const parts = [
      el("h2", {}, "Idle threshold"),
      el(
        "p",
        { class: "muted" },
        "After this long without keyboard or mouse input, foreground time stops counting. " +
          "Full-screen games, videos and presentations never count as idle.",
      ),
    ];
    if (!status) {
      parts.push(el("p", { class: "muted" }, "Start the engine to view or change this setting."));
      return parts;
    }
    if (!current) {
      const d = describeError(currentError);
      parts.push(el("p", { class: "warn-text", role: "alert" }, `Could not read the setting: ${d.title}: ${d.text}`));
      return parts;
    }
    const minMinutes = Math.ceil(current.idle_threshold_min_secs / 60);
    const maxMinutes = Math.floor(current.idle_threshold_max_secs / 60);
    const input = el("input", {
      type: "number",
      id: "idle-minutes",
      min: minMinutes,
      max: maxMinutes,
      step: 1,
      value: Math.round(current.idle_threshold_secs / 60),
    });
    const save = el("button", { type: "button", class: "primary" }, "Save");
    const msg = el("p", { role: "status", hidden: true });
    const show = (kind, text) => {
      msg.className = `notice ${kind}`;
      msg.textContent = text;
      msg.hidden = false;
    };
    save.addEventListener("click", async () => {
      const raw = input.value.trim();
      const minutes = Number(raw);
      if (raw === "" || !Number.isInteger(minutes) || minutes < minMinutes || minutes > maxMinutes) {
        show("err", `Enter a whole number of minutes from ${minMinutes} to ${maxMinutes}.`);
        input.focus();
        return;
      }
      save.disabled = true;
      input.disabled = true;
      try {
        const saved = await api.setSettings(minutes * 60);
        input.value = Math.round(saved.idle_threshold_secs / 60);
        show("ok", `Saved: idle after ${Math.round(saved.idle_threshold_secs / 60)} min without input.`);
      } catch (err) {
        const d = describeError(err);
        show("err", `${d.title}: ${d.text}`);
      } finally {
        save.disabled = false;
        input.disabled = false;
      }
    });
    parts.push(
      el(
        "div",
        { class: "toolbar" },
        el("label", { class: "field", for: "idle-minutes" }, el("span", { class: "muted" }, `Minutes (${minMinutes}\u2013${maxMinutes})`), input),
        save,
      ),
      msg,
    );
    return parts;
  }

  function sourceChoice(value, title, text, current, onPick) {
    const input = el("input", { type: "radio", name: "game-source", value, checked: current === value });
    input.addEventListener("change", () => input.checked && onPick(value));
    return el("label", { class: `radio-row${current === value ? " chosen" : ""}` }, input, el("span", {}, el("strong", {}, title), el("p", { class: "muted" }, text)));
  }

  function lobbyStatusBlock(lobby) {
    const when = (ms) => (ms === null || ms === undefined ? "never" : formatTime(ms));
    const c = lobby.counts;
    const schema = lobby.schema_ok === null || lobby.schema_ok === undefined ? "not checked yet" : lobby.schema_ok ? "compatible" : "not compatible";
    const parts = [
      el("h3", {}, "Game Lobby"),
      keyValues([
        ["Installed", badge(lobby.installed ? "Found" : "Not found", lobby.installed ? "ok" : "warn")],
        ["Import", badge(lobby.mode_active ? (lobby.syncing ? "Active, syncing" : "Active") : "Off", lobby.mode_active ? "ok" : "")],
        ["Last sync", when(lobby.last_success_utc_ms)],
        ["Imported sessions", `${c.imported_sessions} in ${c.games} games`],
      ]),
      diagnostics("Sync details", keyValues([
        ["Last attempt", when(lobby.last_attempt_utc_ms)],
        ["Database layout", schema],
        ["Hidden sessions", `${c.hidden_sessions} (changed or deleted in Game Lobby)`],
        [
          "Last sync changed",
          `${c.last_inserted} added, ${c.last_hidden} hidden, ${c.last_unhidden} shown again` +
            (c.last_skipped_open ? `, ${c.last_skipped_open} still running (skipped until they end)` : "") +
            (c.last_skipped_invalid ? `, ${c.last_skipped_invalid} invalid skipped` : ""),
        ],
      ])),
    ];
    if (lobby.last_error) parts.push(el("p", { class: "warn-text", role: "alert" }, `The last sync failed: ${lobby.last_error}`));
    if (!lobby.installed) {
      parts.push(el("p", { class: "muted" }, "Game Lobby's library database was not found on this PC, so there is nothing to import."));
    }
    const sync = el("button", { type: "button", class: "primary" }, "Sync now");
    sync.disabled = !lobby.installed || !lobby.mode_active;
    sync.addEventListener("click", async () => {
      sync.disabled = true;
      sync.textContent = "Syncing\u2026";
      try {
        const after = await api.gamelobbySyncNow();
        reload({
          kind: "ok",
          text: after.syncing
            ? "The sync is still running; refresh in a moment to see the result."
            : after.last_error
              ? `The sync finished with an error: ${after.last_error}`
              : after.pending_guard_warning
                ? "The sync was held back; see the warning below."
                : `Synced: ${after.counts.last_inserted} sessions added, ${after.counts.last_hidden} hidden, ${after.counts.last_unhidden} shown again.`,
        });
      } catch (err) {
        fail(err);
      }
    });
    if (lobby.mode_active) parts.push(el("div", { class: "toolbar" }, sync));
    if (lobby.pending_guard_warning) parts.push(...guardWarning(lobby));
    return parts;
  }

  function guardWarning(lobby) {
    const slot = el("div", {});
    const accept = el("button", { type: "button", class: "danger" }, "Accept changes\u2026");
    accept.addEventListener("click", () => {
      const cancel = el("button", { type: "button" }, "Cancel");
      const confirm = el("button", { type: "button", class: "danger" }, "Accept changes");
      cancel.addEventListener("click", () => slot.replaceChildren());
      confirm.addEventListener("click", async () => {
        confirm.disabled = true;
        cancel.disabled = true;
        try {
          const after = await api.gamelobbyAcceptChanges();
          reload(
            after.pending_guard_warning
              ? { kind: "err", text: "The changes could not be applied yet; try again in a moment." }
              : { kind: "ok", text: "The Game Lobby changes were applied." },
          );
        } catch (err) {
          fail(err);
        }
      });
      slot.replaceChildren(
        el(
          "div",
          { class: "confirm-box", role: "alertdialog", "aria-label": "Confirm accepting the Game Lobby changes" },
          el("p", { class: "empty-title" }, "Apply the Game Lobby changes?"),
          el(
            "p",
            {},
            "Sessions that Game Lobby no longer reports will be hidden from your games. " +
              "Only accept this if you meant to change or reset Game Lobby.",
          ),
          el("div", { class: "toolbar" }, confirm, cancel),
        ),
      );
      cancel.focus();
    });
    return [
      el(
        "div",
        { class: "confirm-box", role: "alert" },
        el("p", { class: "empty-title" }, "A Game Lobby sync is on hold"),
        el(
          "p",
          {},
          "The last sync would have hidden many of your imported sessions, or the Game Lobby database looks " +
            "replaced (for example reinstalled or restored from an older copy). Nothing has been changed. " +
            "Check Game Lobby first; if the change is expected, accept it.",
        ),
        el("p", { class: "muted" }, lobby.pending_guard_warning),
        el("div", { class: "toolbar" }, accept),
      ),
      slot,
    ];
  }

  function gamesSection(status, games, lobby, gamesError) {
    const parts = [
      el("h2", {}, "Game tracking source"),
      el(
        "p",
        { class: "muted" },
        "Choose one source for new sessions. Switching keeps your game history.",
      ),
    ];
    if (!status) {
      parts.push(el("p", { class: "muted" }, "Start the engine to view or change this setting."));
      return parts;
    }
    if (!games) {
      const d = describeError(gamesError);
      parts.push(el("p", { class: "warn-text", role: "alert" }, `Could not read the setting: ${d.title}: ${d.text}`));
      return parts;
    }
    const pick = async (source) => {
      try {
        await api.setGamesSource(source);
        reload({
          kind: "ok",
          text: source === "gamelobby" ? "Game tracking now imports from Game Lobby." : "Game tracking now uses 2LogIt's own detection.",
        });
      } catch (err) {
        fail(err);
      }
    };
    parts.push(
      sourceChoice(
        "engine",
        "2LogIt's own detection",
        "Detects games on this PC and asks you to confirm new ones.",
        games.source,
        pick,
      ),
      sourceChoice(
        "gamelobby",
        "Game Lobby",
        "Imports sessions from your Game Lobby library on this PC.",
        games.source,
        pick,
      ),
    );
    if (lobby && (games.source === "gamelobby" || lobby.pending_guard_warning)) parts.push(...lobbyStatusBlock(lobby));
    else if (lobby) parts.push(diagnostics("Game Lobby status", lobbyStatusBlock(lobby)));
    else if (gamesError) {
      const d = describeError(gamesError);
      parts.push(el("p", { class: "warn-text", role: "alert" }, `Could not read the Game Lobby status: ${d.title}: ${d.text}`));
    }
    return parts;
  }
  function mediaToggle(id, title, text, checked, onChange) {
    const input = el("input", { type: "checkbox", id, checked });
    input.addEventListener("change", () => onChange(input));
    return el(
      "div",
      { class: "settings-block" },
      el("label", { class: "field check switch", for: id }, input, el("span", {}, title)),
      el("p", { class: "muted" }, text),
    );
  }

  function mediaSection(status, media, mediaStatus, mediaError) {
    const parts = [
      el("h2", {}, "Playback on this PC"),
      el(
        "p",
        { class: "muted" },
        "Choose how 2LogIt detects playback on this PC.",
      ),
    ];
    if (!status) {
      parts.push(el("p", { class: "muted" }, "Start the engine to view or change these settings."));
      return parts;
    }
    if (!media) {
      const d = describeError(mediaError);
      parts.push(el("p", { class: "warn-text", role: "alert" }, `Could not read the settings: ${d.title}: ${d.text}`));
      return parts;
    }
    let current = { ...media };
    const msg = el("p", { role: "status", hidden: true });
    const show = (kind, text) => {
      msg.className = `notice ${kind}`;
      msg.textContent = text;
      msg.hidden = false;
    };
    const save = async (next, okText, revert) => {
      try {
        current = await api.setMediaSettings(next);
        reload({ kind: "ok", text: okText });
      } catch (err) {
        if (revert) revert();
        const d = describeError(err);
        show("err", `${d.title}: ${d.text}`);
      }
    };
    const toggle = (key, onText, offText) => async (input) => {
      input.disabled = true;
      await save({ ...current, [key]: input.checked }, input.checked ? onText : offText, () => {
        input.checked = !input.checked;
      });
      input.disabled = false;
    };

    parts.push(
      mediaToggle(
        "media-controls-switch",
        "Apps that report to Windows",
        "Detects playback from Spotify, browsers and other apps that use Windows media controls.",
        current.media_controls,
        toggle("media_controls", "Windows media controls are on.", "Windows media controls are off."),
      ),
      mediaToggle(
        "media-players-switch",
        "Video files in local players",
        "Identifies videos in VLC, MPC-HC, MPC-BE, PotPlayer and mpv from file and folder names.",
        current.local_players,
        toggle("local_players", "Local player tracking is on.", "Local player tracking is off."),
      ),
    );
    // An engine without song covers sends no such field, so there is nothing to switch.
    if (typeof current.song_covers === "boolean") {
      parts.push(mediaToggle(
        "media-song-covers-switch",
        "Save song covers",
        "Keeps the cover your music apps show in Windows, for songs played on this PC. Covers stay on this PC. Spotify covers are only kept in memory for up to a day and are left out of exported images. Turning this off deletes saved covers.",
        current.song_covers,
        toggle("song_covers", "Song covers are on.", "Song covers are off and saved covers were deleted."),
      ));
    }

    const port = el("input", {
      type: "number",
      id: "media-mpc-port",
      min: 1024,
      max: 65535,
      step: 1,
      value: current.mpc_web_port,
      "aria-describedby": "media-mpc-port-error",
    });
    const portError = el("p", { id: "media-mpc-port-error", class: "field-error", role: "alert", hidden: true });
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
      await save({ ...current, mpc_web_port: n }, `The MPC-HC web interface port is now ${n}.`);
      savePort.disabled = false;
    });
    parts.push(diagnostics("MPC-HC / MPC-BE", [
      mediaToggle(
        "media-mpc-switch",
        "Use the player's web interface",
        "Tracks pauses more accurately. In the player, turn on Options > Player > Web Interface > Listen on port.",
        current.mpc_web,
        toggle("mpc_web", "The MPC-HC web interface is on.", "The MPC-HC web interface is off."),
      ),
      el(
        "div",
        { class: "toolbar" },
        el("label", { class: "field", for: "media-mpc-port" }, el("span", { class: "muted" }, "MPC-HC web interface port (1024–65535)"), port),
        savePort,
      ),
      portError,
    ]), msg);

    if (mediaStatus) {
      const mpc =
        mediaStatus.mpc_web_reachable === null || mediaStatus.mpc_web_reachable === undefined
          ? "not checked (off, or MPC-HC is not running)"
          : mediaStatus.mpc_web_reachable
            ? "reachable"
            : "not reachable (is \"Listen on port\" on, with this port?)";
      parts.push(
        diagnostics("Playback status", keyValues([
          ["Tracking", badge(mediaStatus.running ? "Running" : "Not running", mediaStatus.running ? "ok" : "warn")],
          [
            "Windows media controls",
            badge(mediaStatus.media_controls_active ? "Active" : "Not active", mediaStatus.media_controls_active ? "ok" : ""),
          ],
          ["Sessions reported by Windows", mediaStatus.media_sessions],
          ["Local players running", mediaStatus.players_running],
          ["MPC-HC web interface", mpc],
        ])),
      );
      if (mediaStatus.media_controls_error) {
        parts.push(el("p", { class: "warn-text", role: "alert" }, `Windows media controls could not be used: ${mediaStatus.media_controls_error}`));
      }
    }
    return parts;
  }

  function stopControl(slot) {
    const stop = el("button", { type: "button" }, "Stop tracking");
    stop.addEventListener("click", () => {
      const cancel = el("button", { type: "button" }, "Cancel");
      const confirm = el("button", { type: "button", class: "danger" }, "Stop tracking");
      const box = el(
        "div",
        { class: "confirm-box", role: "alertdialog", "aria-label": "Confirm stopping the engine" },
        el("p", { class: "empty-title" }, "Stop tracking?"),
        el(
          "p",
          {},
          "2LogIt will stop recording activity until you start tracking again or sign in to Windows (if start-up is on).",
        ),
        el("div", { class: "toolbar" }, confirm, cancel),
      );
      cancel.addEventListener("click", () => slot.replaceChildren(stop));
      confirm.addEventListener("click", async () => {
        confirm.disabled = true;
        cancel.disabled = true;
        confirm.textContent = "Stopping…";
        try {
          const gone = await api.stopEngine();
          reload(
            gone
              ? { kind: "ok", text: "Tracking is off until you start it again or sign in next time." }
              : { kind: "err", text: "Tracking is still stopping. Refresh in a moment to see the updated status." },
          );
        } catch (err) {
          fail(err);
        }
      });
      slot.replaceChildren(box);
      cancel.focus();
    });
    slot.replaceChildren(stop);
  }

  function engineSection(status, statusError) {
    const slot = el("div", { class: "toolbar" });
    const parts = [el("h2", {}, "Tracking status")];
    if (status) {
      // Drawn again when the pause ends by itself, or in the sidebar or tray.
      const live = el("div", {});
      const draw = (until) => live.replaceChildren(
        keyValues([["Status", until ? badge("Paused", "warn") : badge("On", "ok")]]),
        el("p", { class: "muted" }, "Activity tracking continues when you close the dashboard."),
        ...pauseControls(until, (text) => reload({ kind: "ok", text }), fail),
      );
      draw(status.paused_until_ms);
      onPauseChange(draw);
      parts.push(
        live,
        slot,
      );
      stopControl(slot);
    } else if (statusError && statusError.code === "engine_not_running") {
      const start = startEngineButton((result, failure) => {
        if (result) {
          reload({ kind: "ok", text: result.already_running ? "Tracking was already on." : "Tracking is on." });
        } else {
          reload({ kind: "err", text: `${failure.title}: ${failure.text}` });
        }
      });
      start.textContent = "Start tracking";
      parts.push(
        keyValues([["Status", badge("Off", "warn")]]),
        el("div", { class: "toolbar" }, start),
      );
    } else {
      parts.push(keyValues([["Status", badge("Unavailable", "warn")]]), el("p", { class: "muted" }, "Tracking status could not be checked. Refresh the dashboard and try again."));
    }
    return parts;
  }

  const buttons = categories.map(([id, title]) => el("button", {
    type: "button",
    class: "settings-category",
    "aria-pressed": String(category === id),
    onclick: () => {
      if (category === id) return;
      category = id;
      buttons.forEach((button, index) => {
        button.setAttribute("aria-pressed", String(categories[index][0] === id));
      });
      view.reload();
    },
  }, title));
  const navigation = el("div", { class: "settings-categories", role: "group", "aria-label": "Settings categories" }, buttons);

  view = mountView(container, {
    title: "Settings",
    async load(out) {
      const selected = category;
      const [status, statusError] = await readSettings(api.status);
      const panels = [];
      if (selected === "general") {
        const [[startup, startupError], [updates, updatesError], [idle, idleError]] = await Promise.all([
          readSettings(api.autostartStatus),
          readSettings(api.updateStatus),
          status ? readSettings(api.getSettings) : [null, null],
        ]);
        panels.push(
          engineSection(status, statusError),
          startup ? autostartSection(startup) : el("p", { role: "alert" }, describeError(startupError).text),
          updates ? updatesSection(updates) : el("p", { role: "alert" }, describeError(updatesError).text),
          idleSection(status, idle, idleError),
          onlineArtworkSection(),
          cleanupSection(Boolean(status)),
          diagnostics("Developer options", el("div", { class: "toolbar" },
            technicalViews.map(([id, label]) => el("button", {
              type: "button",
              onclick: () => openView(id),
            }, label)))),
        );
      } else if (!status) {
        panels.push(engineSection(status, statusError));
      } else if (selected === "games") {
        const [[games, gamesError], [lobby, lobbyError]] = await Promise.all([
          readSettings(api.gamesSettings), readSettings(api.gamelobbyStatus),
        ]);
        panels.push(gamesSection(status, games, lobby, gamesError || lobbyError));
      } else if (selected === "media") {
        const [[media, mediaError], [mediaStatus]] = await Promise.all([
          readSettings(api.mediaSettings), readSettings(api.mediaStatus),
        ]);
        panels.push(mediaSection(status, media, mediaStatus, mediaError));
      } else if (selected === "music") {
        const [music, error] = await readSettings(api.musicServices);
        panels.push(musicServicesBlock(music, error));
      } else if (selected === "servers") {
        const [[servers, serversError], [stremio, stremioError], [stremioStatus], [trakt, traktError]] = await Promise.all([
          readSettings(api.mediaServers), readSettings(api.stremioSettings), readSettings(api.stremioStatus),
          readSettings(api.traktStatus),
        ]);
        panels.push(
          mediaServersBlock(servers, serversError),
          stremioBlock(stremio, stremioStatus, stremioError),
          traktBlock(trakt, traktError),
        );
      } else if (selected === "websites") {
        const [[web, webError], [webStatus], [setup, setupError]] = await Promise.all([
          readSettings(api.webSettings), readSettings(api.webStatus), readSettings(api.webSetupInfo),
        ]);
        panels.push(websitesBlock(web, webStatus, setup, webError || setupError));
      } else if (selected === "imports") {
        panels.push(importsBlock());
      }
      if (notice && selected === category) {
        out.append(el("p", { class: notice.kind === "ok" ? "notice ok" : "notice err", role: "status" }, notice.text));
        notice = null;
      }
      out.append(el("div", { class: "settings-panels" },
        panels.map((panel) => el("section", { class: "settings-panel" }, panel))));
    },
  });
  container.querySelector(".view-head").after(navigation);
}
