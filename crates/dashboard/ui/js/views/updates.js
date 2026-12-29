// Updates of the app: the section in Settings > General, and the box in the
// sidebar that asks once about the daily check and says when there is an
// update. The rules (consent, signature, addresses) are in updates.rs.

import { api, describeError } from "../api.js";
import { el, keyValues } from "../dom.js";
import { formatBytes } from "../format.js";

const box = document.getElementById("update-status");

const errorText = (err) => describeError(err).text;

/** The section's parts; `status`: from api.updateStatus(). */
export function updatesSection(status) {
  const parts = [el("h2", {}, "Updates"), keyValues([["Installed version", status.version]])];
  if (!status.available) {
    parts.push(el("p", { class: "muted" }, "This version cannot update itself. New versions appear on github.com/m72b/2LogIt under Releases."));
    return parts;
  }

  const result = el("div", {});
  const msg = el("p", { role: "status", hidden: true });
  const show = (kind, text) => {
    msg.className = `notice ${kind}`;
    msg.textContent = text;
    msg.hidden = false;
  };

  const daily = el("input", { type: "checkbox", id: "update-daily", checked: status.daily === true });
  daily.addEventListener("change", async () => {
    daily.disabled = true;
    try {
      await api.setUpdateCheck(daily.checked);
      hideBox();
    } catch (err) {
      daily.checked = !daily.checked;
      show("err", errorText(err));
    } finally {
      daily.disabled = false;
    }
  });

  const check = el("button", { type: "button", class: "primary" }, "Check for updates");
  check.addEventListener("click", async () => {
    check.disabled = true;
    check.textContent = "Checking\u2026";
    msg.hidden = true;
    result.replaceChildren();
    try {
      const found = await api.updateCheck();
      if (found) result.replaceChildren(foundBlock(found, check, show));
      else show("ok", "You have the newest version.");
    } catch (err) {
      show("err", errorText(err));
    } finally {
      check.disabled = false;
      check.textContent = "Check for updates";
    }
  });

  if (status.found) result.append(foundBlock(status.found, check, show));
  parts.push(
    el("label", { class: "field check switch", for: "update-daily" }, daily, el("span", {}, "Check for updates every day")),
    el(
      "p",
      { class: "muted" },
      "When you open 2LogIt, it asks GitHub once a day for the newest version. Your history is never sent. GitHub sees your IP address, as with any download.",
    ),
    el("div", { class: "toolbar" }, check),
    result,
    msg,
  );
  return parts;
}

function foundBlock(found, check, show) {
  const install = el("button", { type: "button", class: "primary" }, "Install and restart");
  const state = el("p", { class: "muted", role: "status", hidden: true });
  const bar = el("progress", { class: "import-progress", max: 1, hidden: true, "aria-label": "Download progress" });

  install.addEventListener("click", async () => {
    install.disabled = true;
    check.disabled = true;
    state.hidden = false;
    state.textContent = "Downloading\u2026";
    const timer = setInterval(async () => {
      try {
        const p = await api.updateProgress();
        bar.hidden = p.phase !== "downloading";
        if (p.phase === "downloading") {
          if (p.total) bar.value = p.downloaded / p.total;
          else bar.removeAttribute("value");
          state.textContent = `Downloading\u2026 ${formatBytes(p.downloaded)}${p.total ? ` of ${formatBytes(p.total)}` : ""}`;
        } else if (p.phase === "copying") {
          state.textContent = "Saving a copy of your history\u2026";
        } else if (p.phase === "installing") {
          state.textContent = "Starting the installer. 2LogIt opens again when it is done.";
        }
      } catch {
        // The installation itself reports what went wrong.
      }
    }, 300);
    try {
      // Ends this program when it succeeds.
      await api.updateInstall(found.version);
    } catch (err) {
      show("err", errorText(err));
      install.disabled = false;
      check.disabled = false;
      state.hidden = true;
    } finally {
      clearInterval(timer);
      bar.hidden = true;
    }
  });

  return el(
    "div",
    { class: "update-found" },
    el("h3", {}, `2LogIt ${found.version} is available`),
    found.notes ? el("p", { class: "update-notes" }, found.notes) : null,
    el(
      "p",
      { class: "muted" },
      "2LogIt first saves a copy of your history, without sign-ins and pictures. Recording stops for a moment while the update installs.",
    ),
    el("div", { class: "toolbar" }, install),
    bar,
    state,
  );
}

function hideBox() {
  if (!box) return;
  box.hidden = true;
  box.replaceChildren();
}

function showBox(...content) {
  if (!box) return;
  box.replaceChildren(...content);
  box.hidden = false;
}

/** At startup: ask once, or do the daily check. `openSettings` shows it. */
export async function startUpdates(openSettings) {
  let status;
  try {
    status = await api.updateStatus();
  } catch {
    return;
  }
  if (!status.available) return;
  if (status.daily === null) {
    ask(openSettings);
    return;
  }
  await dailyCheck(openSettings);
}

function ask(openSettings) {
  const answer = (text, daily) => {
    const button = el("button", { type: "button" }, text);
    button.addEventListener("click", async () => {
      try {
        await api.setUpdateCheck(daily);
      } catch {
        return; // still open: the question stays
      }
      hideBox();
      if (daily) await dailyCheck(openSettings);
    });
    return button;
  };
  showBox(
    el("span", {}, "Check GitHub for updates every day? It sees your IP address, never your history."),
    answer("Yes", true),
    answer("No", false),
  );
}

async function dailyCheck(openSettings) {
  let found = null;
  try {
    found = await api.updateCheckDaily();
  } catch {
    return;
  }
  if (!found) return;
  const view = el("button", { type: "button" }, "View");
  view.addEventListener("click", () => {
    hideBox();
    openSettings();
  });
  showBox(el("span", {}, `2LogIt ${found.version} is available`), view);
}
