// "Clean up old entries" (Settings > General, protocol 15): count what older
// versions saved but 2LogIt no longer keeps, confirm, then delete it. The
// engine copies the database first.

import { api, describeError } from "../api.js";
import { el, keyValues } from "../dom.js";
import { formatBytes } from "../format.js";

const entries = (n) => `${n} ${n === 1 ? "entry" : "entries"}`;

function errorText(err) {
  if (err && err.code === "timeout") {
    return "The clean-up is taking a while and goes on in the background. Check again in a minute.";
  }
  const d = describeError(err);
  return `${d.title}: ${d.text}`;
}

/** The section's parts; `engineOn`: the engine answered its status. */
export function cleanupSection(engineOn) {
  const parts = [
    el("h2", {}, "Clean up old entries"),
    el(
      "p",
      { class: "muted" },
      "Older versions of 2LogIt also saved programs that only ran in the background, and apps and " +
        "websites you only switched past for a few seconds. This removes those entries. Entries you " +
        "changed, tagged or imported always stay, and games, music, videos and your own activities are " +
        "not touched.",
    ),
  ];
  if (!engineOn) {
    parts.push(el("p", { class: "muted" }, "Start the engine to use this."));
    return parts;
  }

  const result = el("div", {});
  const msg = el("p", { role: "status", hidden: true });
  const show = (kind, text) => {
    msg.className = `notice ${kind}`;
    msg.textContent = text;
    msg.hidden = false;
  };
  const check = el("button", { type: "button" }, "Check");

  function confirmDelete(total, slot, start) {
    const cancel = el("button", { type: "button" }, "Cancel");
    const go = el("button", { type: "button", class: "danger" }, `Delete ${entries(total)}`);
    cancel.addEventListener("click", () => slot.replaceChildren(start));
    go.addEventListener("click", async () => {
      go.disabled = true;
      cancel.disabled = true;
      check.disabled = true;
      go.textContent = "Deleting\u2026";
      try {
        const done = await api.cleanupRun();
        result.replaceChildren();
        if (done.backup_path) {
          show("ok", `Deleted ${entries(done.deleted.total)}. A copy of your history from before was saved here: ${done.backup_path}`);
        } else {
          show("ok", "Nothing needed cleaning up.");
        }
      } catch (err) {
        slot.replaceChildren(start);
        show("err", errorText(err));
      } finally {
        check.disabled = false;
      }
    });
    slot.replaceChildren(
      el(
        "div",
        { class: "confirm-box", role: "alertdialog", "aria-label": "Confirm deleting old entries" },
        el("p", { class: "empty-title" }, `Delete ${entries(total)}?`),
        el(
          "p",
          {},
          "They cannot be brought back in 2LogIt. A copy of your history is saved first, next to the " +
            "database, and kept for at least 14 days. Sign-ins and pictures are not in the copy.",
        ),
        el("div", { class: "toolbar" }, go, cancel),
      ),
    );
    cancel.focus();
  }

  check.addEventListener("click", async () => {
    check.disabled = true;
    msg.hidden = true;
    result.replaceChildren();
    try {
      const preview = await api.cleanupPreview();
      const e = preview.entries;
      if (!e.total) {
        show("ok", "Nothing to clean up.");
        return;
      }
      const slot = el("div", { class: "toolbar" });
      const start = el("button", { type: "button", class: "danger" }, `Delete ${entries(e.total)}\u2026`);
      start.addEventListener("click", () => confirmDelete(e.total, slot, start));
      slot.replaceChildren(start);
      result.replaceChildren(
        keyValues([
          ["Apps in front for less than 5 seconds", e.app_foreground],
          ["Websites in front for less than 5 seconds", e.web_active],
          ["Background time of apps you did not use", e.app_running],
        ]),
        el(
          "p",
          { class: "muted" },
          `Your database is ${formatBytes(preview.db_file_bytes)}. The copy made before deleting needs about as much free space.`,
        ),
        slot,
      );
    } catch (err) {
      show("err", errorText(err));
    } finally {
      check.disabled = false;
    }
  });

  parts.push(el("div", { class: "toolbar" }, check), result, msg);
  return parts;
}
