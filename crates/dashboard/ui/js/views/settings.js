import { api, describeError } from "../api.js";
import { badge, el, keyValues } from "../dom.js";
import { startEngineButton } from "../engine-controls.js";
import { formatUptime } from "../format.js";
import { mountView } from "../view.js";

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
      if (notice) {
        out.append(el("p", { class: notice.kind === "ok" ? "notice ok" : "notice err", role: "status" }, notice.text));
        notice = null;
      }
      out.append(...autostartSection(info), ...idleSection(status, current, currentError), ...engineSection(status, statusError));
    },
  });
}
