import { api } from "../api.js";
import { badge, el, keyValues, labeled } from "../dom.js";
import { errText, message, pollWhileConnected, when } from "./media-servers.js";

const redirectUri = "http://127.0.0.1:47822/2logit/trakt/callback";
const signInPollMs = 1500;

export function traktBlock(initial, error) {
  let status = initial;
  let busy = false;
  let revision = 0;
  const info = el("div", {});
  const notice = el("div", {});
  const clientId = el("input", { type: "text", autocomplete: "off", required: true, spellcheck: false });
  const signIn = el("button", { type: "submit", class: "primary" }, "Sign in to Trakt");
  const sync = el("button", { type: "button", class: "primary", onclick: syncHistory }, "Sync now");
  const disconnect = el("button", { type: "button", onclick: disconnectAccount }, "Disconnect Trakt");
  const form = el("form", { onsubmit: beginSignIn },
    el("details", { class: "howto" },
      el("summary", {}, "Set up a Trakt developer app"),
      el("p", {}, "Create a Development app in Trakt's developer portal. Register this redirect URI and paste its Client ID below."),
      labeled("Redirect URI", el("input", { type: "text", readOnly: true, value: redirectUri, onfocus: (event) => event.target.select() }))),
    el("div", { class: "toolbar" }, labeled("Trakt Client ID", clientId), signIn));
  const actions = el("div", { hidden: true }, el("div", { class: "toolbar" }, sync, disconnect));
  const root = el("section", { class: "settings-block wide", "aria-label": "Trakt" },
    el("h3", {}, "Trakt"),
    el("p", { class: "muted" }, "Import movie and episode watch history. Trakt watch durations are estimated from the runtime."),
    info, form, actions, notice);

  function paint() {
    const signedIn = Boolean(status?.signed_in);
    form.hidden = !status || signedIn;
    actions.hidden = !signedIn;
    clientId.disabled = signIn.disabled = busy;
    sync.disabled = disconnect.disabled = busy || Boolean(status?.syncing);
    if (!status) {
      info.replaceChildren();
      return;
    }
    const state = status.syncing ? badge("Syncing", "info") : signedIn ? badge("Connected", "ok") : badge("Signed out", "warn");
    const summary = signedIn ? [["Last sync", when(status.last_sync_utc_ms)]] : [];
    if (signedIn && status.last_sync_utc_ms != null) {
      summary.push(["Last sync results", `${status.imported} added, ${status.skipped} skipped`]);
    }
    info.replaceChildren(keyValues([["Status", state], ...summary]));
    if (status.history_limited) {
      info.append(el("p", { class: "muted" }, "Synced the 2,500 most recent history entries."));
    }
    if (status.last_error) {
      info.append(el("p", { class: "warn-text" }, `Last sync: ${status.last_error}`));
    }
  }

  async function refresh() {
    const attempt = revision;
    if (busy) return;
    try {
      const current = await api.traktStatus();
      if (attempt !== revision || !root.isConnected) return;
      if (!status) notice.replaceChildren();
      status = current;
      paint();
    } catch (err) {
      if (attempt === revision && root.isConnected && !status) message(notice, "err", errText(err));
    }
  }

  async function run(action) {
    if (busy) return;
    revision++;
    busy = true;
    notice.replaceChildren();
    paint();
    try {
      await action();
    } catch (err) {
      message(notice, "err", errText(err));
    } finally {
      busy = false;
      paint();
    }
  }

  async function beginSignIn(event) {
    event.preventDefault();
    const id = clientId.value.trim();
    if (!id) {
      message(notice, "err", "Enter the Client ID from your Trakt developer app.");
      return;
    }
    await run(async () => {
      message(notice, "ok", "Opening the Trakt sign-in page…");
      const start = await api.traktSignInStart(id);
      message(notice, "ok", "Approve access in your browser, then return to 2LogIt.");
      while (root.isConnected) {
        await new Promise((resolve) => setTimeout(resolve, signInPollMs));
        if (!root.isConnected) return;
        const result = await api.traktSignInPoll(start.sign_in_id);
        if (result.state === "granted") {
          status = await api.traktStatus();
          clientId.value = "";
          message(notice, "ok", "Connected to Trakt. Select Sync now to import your watch history.");
          return;
        }
        if (result.state !== "waiting" || Date.now() >= start.expires_utc_ms) {
          const fallback = result.state === "denied"
            ? "Access was declined on the Trakt sign-in page."
            : "Trakt sign-in did not finish. Try again.";
          message(notice, "err", result.message || fallback);
          return;
        }
      }
    });
  }

  function syncHistory() {
    return run(async () => {
      status = await api.traktSyncNow();
    });
  }

  function disconnectAccount() {
    return run(async () => {
      status = await api.traktDisconnect();
      message(notice, "ok", "Disconnected from Trakt.");
    });
  }

  if (error) message(notice, "err", errText(error));
  paint();
  pollWhileConnected(root, refresh);
  return root;
}
