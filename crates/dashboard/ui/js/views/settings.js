import { api, describeError } from "../api.js";
import { badge, el, keyValues } from "../dom.js";
import { startEngineButton } from "../engine-controls.js";
import { formatTime, formatUptime } from "../format.js";
import { mountView } from "../view.js";
import { importsBlock } from "./imports.js";
import { mediaServersBlock, stremioBlock } from "./media-servers.js";

const AUTOSTART_TEXT = {
  on: "On: the engine starts in the background when you sign in to Windows.",
  off: "Off: the engine does not start by itself. Start it here, or turn this on.",
  disabled_by_windows:
    "Switched off in Windows (Task Manager > Startup apps, or Settings > Apps > Startup). " +
    "Turning this switch on here enables it again.",
  stale: "The start-up entry points to a different location than this app.",
};

export function settings(container) {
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

    const status = el("p", { class: "muted" }, AUTOSTART_TEXT[info.state] || "");
    const parts = [
      el("h2", {}, "Start-up"),
      el("label", { class: "field check switch", for: "autostart-switch" }, toggle, el("span", {}, "Start 2LogIt when I sign in")),
      status,
    ];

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
        keyValues([
          ["Registered", info.stored_command],
          ["Should be", info.expected_command],
        ]),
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
      el("p", { class: "muted" }, `Currently ${current.idle_threshold_secs} s.`),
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
        ["Last attempt", when(lobby.last_attempt_utc_ms)],
        ["Last error", lobby.last_error || "none"],
        ["Database layout", schema],
        ["Imported sessions", `${c.imported_sessions} in ${c.games} games`],
        ["Hidden sessions", `${c.hidden_sessions} (changed or deleted in Game Lobby)`],
        [
          "Last sync changed",
          `${c.last_inserted} added, ${c.last_hidden} hidden, ${c.last_unhidden} shown again` +
            (c.last_skipped_open ? `, ${c.last_skipped_open} still running (skipped until they end)` : "") +
            (c.last_skipped_invalid ? `, ${c.last_skipped_invalid} invalid skipped` : ""),
        ],
      ]),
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
    parts.push(
      el("div", { class: "toolbar" }, sync),
      lobby.mode_active ? null : el("p", { class: "muted" }, "Choose Game Lobby above to turn the import on."),
    );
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
        "Only one source records games at a time. Game data already recorded by the other source is kept " +
          "and is not deleted when you switch.",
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
        "Notices games running on this PC (full-screen programs and programs in game library folders) and asks you to confirm new ones.",
        games.source,
        pick,
      ),
      sourceChoice(
        "gamelobby",
        "Game Lobby",
        "Imports play sessions from Game Lobby's library on this PC (read-only). 2LogIt's own game detection is switched off; application tracking continues.",
        games.source,
        pick,
      ),
    );
    if (lobby) parts.push(...lobbyStatusBlock(lobby));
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
      el("h2", {}, "Media"),
      el(
        "p",
        { class: "muted" },
        "2LogIt records what you watch and listen to: shows, movies, videos and music. Changes apply right away, " +
          "without restarting the engine. Your playback data stays on this PC.",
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
        "Browsers (YouTube, Netflix, ...), Spotify, the Media Player app and other players that show up in the Windows volume and media pop-up.",
        current.media_controls,
        toggle("media_controls", "Windows media controls are on.", "Windows media controls are off."),
      ),
      mediaToggle(
        "media-players-switch",
        "Video files in local players",
        "Recognizes the show, episode or movie from the file name when you play a file in VLC, MPC-HC / MPC-BE, PotPlayer or mpv. Only the file name and folder names are read.",
        current.local_players,
        toggle("local_players", "Local player tracking is on.", "Local player tracking is off."),
      ),
      mediaToggle(
        "media-mpc-switch",
        "MPC-HC web interface",
        "Lets 2LogIt see which file is open and when it's paused in MPC-HC / MPC-BE for more exact times. Off by default. To use it, turn on " +
          "Options > Player > Web Interface > \"Listen on port\" in MPC-HC. 2LogIt only talks to it on this PC (127.0.0.1).",
        current.mpc_web,
        toggle("mpc_web", "The MPC-HC web interface is on.", "The MPC-HC web interface is off."),
      ),
    );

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
    parts.push(
      el(
        "div",
        { class: "toolbar" },
        el("label", { class: "field", for: "media-mpc-port" }, el("span", { class: "muted" }, "MPC-HC web interface port (1024–65535)"), port),
        savePort,
      ),
      portError,
      msg,
    );

    if (mediaStatus) {
      const mpc =
        mediaStatus.mpc_web_reachable === null || mediaStatus.mpc_web_reachable === undefined
          ? "not checked (off, or MPC-HC is not running)"
          : mediaStatus.mpc_web_reachable
            ? "reachable"
            : "not reachable (is \"Listen on port\" on, with this port?)";
      parts.push(
        el("h3", {}, "Media status"),
        keyValues([
          ["Tracking", badge(mediaStatus.running ? "Running" : "Not running", mediaStatus.running ? "ok" : "warn")],
          [
            "Windows media controls",
            badge(mediaStatus.media_controls_active ? "Active" : "Not active", mediaStatus.media_controls_active ? "ok" : ""),
          ],
          ["Media controls error", mediaStatus.media_controls_error || "none"],
          ["Sessions reported by Windows", mediaStatus.media_sessions],
          ["Local players running", mediaStatus.players_running],
          ["MPC-HC web interface", mpc],
        ]),
      );
      if (mediaStatus.media_controls_error) {
        parts.push(el("p", { class: "warn-text", role: "alert" }, `Windows media controls could not be used: ${mediaStatus.media_controls_error}`));
      }
    }
    return parts;
  }

  function stopControl(slot) {
    const stop = el("button", { type: "button" }, "Stop engine");
    stop.addEventListener("click", () => {
      const cancel = el("button", { type: "button" }, "Cancel");
      const confirm = el("button", { type: "button", class: "danger" }, "Stop engine");
      const box = el(
        "div",
        { class: "confirm-box", role: "alertdialog", "aria-label": "Confirm stopping the engine" },
        el("p", { class: "empty-title" }, "Stop the engine?"),
        el(
          "p",
          {},
          "While the engine is stopped, nothing is tracked. Tracking resumes when you press " +
            "Start engine here or the next time you sign in to Windows (if start-up is on).",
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
              ? { kind: "ok", text: "The engine has stopped. Tracking is paused until you start it again or sign in next time." }
              : { kind: "err", text: "The engine acknowledged the request but is still shutting down; refresh in a moment." },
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
    const parts = [el("h2", {}, "Engine")];
    if (status) {
      parts.push(
        keyValues([
          ["Status", badge("Running", "ok")],
          ["Process ID", status.pid],
          ["Uptime", formatUptime(status.uptime_secs)],
          ["Engine version", status.engine_version],
        ]),
        slot,
        el("p", { class: "muted" }, "Closing the dashboard never stops the engine."),
      );
      stopControl(slot);
    } else if (statusError && statusError.code === "engine_not_running") {
      parts.push(
        keyValues([["Status", badge("Not running", "warn")]]),
        el("div", { class: "toolbar" }, startEngineButton((result, failure) => {
          if (result) {
            reload({
              kind: "ok",
              text: result.already_running ? "The engine was already running." : "The engine is running.",
            });
          } else {
            reload({ kind: "err", text: `${failure.title}: ${failure.text}` });
          }
        })),
      );
    } else {
      const d = describeError(statusError);
      parts.push(keyValues([["Status", badge("Unavailable", "warn")]]), el("p", {}, `${d.title}: ${d.text}`));
    }
    return parts;
  }

  view = mountView(container, {
    title: "Settings",
    async load(out) {
      const info = await api.autostartStatus();
      let status = null;
      let statusError = null;
      try {
        status = await api.status();
      } catch (err) {
        statusError = err;
      }
      let current = null;
      let currentError = null;
      if (status) {
        try {
          current = await api.getSettings();
        } catch (err) {
          currentError = err;
        }
      }
      let games = null;
      let gamesError = null;
      let lobby = null;
      if (status) {
        try {
          games = await api.gamesSettings();
          lobby = await api.gamelobbyStatus();
        } catch (err) {
          gamesError = err;
        }
      }
      let media = null;
      let mediaStatus = null;
      let mediaError = null;
      if (status) {
        try {
          media = await api.mediaSettings();
          mediaStatus = await api.mediaStatus().catch(() => null);
        } catch (err) {
          mediaError = err;
        }
      }
      let servers = null;
      let serversError = null;
      let stremio = null;
      let stremioStatus = null;
      let stremioError = null;
      if (status) {
        try {
          servers = await api.mediaServers();
        } catch (err) {
          serversError = err;
        }
        try {
          stremio = await api.stremioSettings();
          stremioStatus = await api.stremioStatus().catch(() => null);
        } catch (err) {
          stremioError = err;
        }
      }
      if (notice) {
        out.append(el("p", { class: notice.kind === "ok" ? "notice ok" : "notice err", role: "status" }, notice.text));
        notice = null;
      }
      out.append(...autostartSection(info), ...idleSection(status, current, currentError), ...gamesSection(status, games, lobby, gamesError), ...mediaSection(status, media, mediaStatus, mediaError), ...(status ? [mediaServersBlock(servers, serversError), stremioBlock(stremio, stremioStatus, stremioError), importsBlock()] : []), ...engineSection(status, statusError));
    },
  });
}
