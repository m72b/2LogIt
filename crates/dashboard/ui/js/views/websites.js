// Settings > Websites: the switch, the setup steps per browser and the sites
// that are never recorded.

import { api } from "../api.js";
import { badge, el, keyValues } from "../dom.js";
import { errText, pollWhileConnected, when } from "./media-servers.js";

const NAMES = {
  "firefox.exe": "Firefox", "chrome.exe": "Chrome", "msedge.exe": "Edge",
  "brave.exe": "Brave", "opera.exe": "Opera", "vivaldi.exe": "Vivaldi",
};

/** The site name in a line the user typed or pasted; an address loses everything else. */
export function siteName(line) {
  const text = line.trim();
  try {
    return new URL(text.includes("://") ? text : `https://${text}`).hostname || text;
  } catch {
    return text;
  }
}

export function websitesBlock(first, firstStatus, setup, error) {
  const root = el("div", { class: "settings-block wide" }, el("h3", {}, "Websites"));
  if (error) {
    root.append(el("p", { class: "warn-text", role: "alert" }, `Could not read the website settings: ${errText(error)}`));
    return root;
  }
  let current = first;
  const msg = el("p", { role: "status", hidden: true });
  const show = (kind, text) => {
    msg.className = `notice ${kind}`;
    msg.textContent = text;
    msg.hidden = false;
  };

  const enable = el("input", { type: "checkbox", id: "web-enable", checked: current.enabled });
  enable.addEventListener("change", async () => {
    enable.disabled = true;
    try {
      current = await api.setWebSettings({ ...current, enabled: enable.checked });
      show("ok", current.enabled ? "Website tracking is on. Add the extension to your browser next." : "Website tracking is off.");
    } catch (err) {
      show("err", errText(err));
      // Part of the change may have been saved: show what is true now.
      try {
        current = await api.webSettings();
      } catch {}
    }
    enable.checked = current.enabled;
    enable.disabled = false;
    await checkSetup();
    await refreshStatus();
  });

  // The switch is on, but browsers cannot find the app.
  const repairButton = el("button", { type: "button" }, "Repair");
  const repair = el("div", {}, el("div", { class: "toolbar" }, el("span", { class: "warn-text", role: "alert" }, "The browser setup is incomplete."), repairButton));
  repairButton.addEventListener("click", async () => {
    repairButton.disabled = true;
    try {
      current = await api.setWebSettings(current);
      show("ok", "The browser setup is repaired.");
    } catch (err) {
      show("err", errText(err));
    }
    repairButton.disabled = false;
    await checkSetup();
  });
  async function checkSetup() {
    try {
      setup = await api.webSetupInfo();
    } catch {}
    repair.hidden = !current.enabled || setup.registered;
  }
  repair.hidden = !current.enabled || setup.registered;

  const firefox = el("button", { type: "button", class: "primary" }, "Add to Firefox");
  firefox.addEventListener("click", async () => {
    firefox.disabled = true;
    try {
      await api.addToFirefox();
      show("ok", "Firefox is opening. Press “Add” there.");
    } catch (err) {
      show("err", errText(err));
    }
    firefox.disabled = false;
  });

  // Opens the extension's store page in the browser of the button.
  const storeNames = { chrome: "Chrome", edge: "Edge", brave: "Brave" };
  const stores = setup.store_browsers.map((browser) => {
    const button = el("button", { type: "button", class: "primary" }, `Add to ${storeNames[browser]}`);
    button.addEventListener("click", async () => {
      button.disabled = true;
      try {
        await api.openExtensionStore(browser);
        show("ok", `The Chrome Web Store is opening in ${storeNames[browser]}. Press “Add to Chrome” there.`);
      } catch (err) {
        show("err", errText(err));
      }
      button.disabled = false;
    });
    return button;
  });

  const status = el("div", {});
  function paintStatus(s) {
    if (!s.enabled) {
      status.replaceChildren(el("p", { class: "muted" }, "Website tracking is off."));
    } else if (!s.browsers.length) {
      status.replaceChildren(el("p", { class: "muted" }, "No browser has connected yet. Add the extension, then switch to a tab in that browser."));
    } else {
      status.replaceChildren(keyValues(s.browsers.map((b) => [
        NAMES[b.browser] || b.browser,
        el("span", {}, badge("Set up", "ok"), ` last heard ${when(b.last_report_utc_ms)}`),
      ])));
    }
  }
  async function refreshStatus() {
    try {
      paintStatus(await api.webStatus());
    } catch (err) {
      status.replaceChildren(el("p", { class: "warn-text", role: "alert" }, `Could not read the status: ${errText(err)}`));
    }
  }

  const never = el("textarea", { id: "web-never", class: "never-sites", spellcheck: "false", "aria-describedby": "web-never-help" });
  never.value = current.never.join("\n");
  const save = el("button", { type: "button", class: "primary" }, "Save list");
  save.addEventListener("click", async () => {
    save.disabled = true;
    try {
      const sites = never.value.split("\n").filter((line) => line.trim()).map(siteName);
      current = await api.setWebSettings({ ...current, never: sites });
      never.value = current.never.join("\n");
      show("ok", "The list is saved.");
    } catch (err) {
      show("err", errText(err));
    }
    save.disabled = false;
  });

  root.append(
    el("p", { class: "muted" }, "See how long you spend on each site. A small browser extension tells 2LogIt the name of the site in front, such as youtube.com. Page addresses, titles, searches and contents never leave the browser, and private windows are not recorded."),
    el("div", { class: "settings-block" }, el("label", { class: "field check switch", for: "web-enable" }, enable, el("span", {}, "Record the sites I use"))),
    msg,
    repair,
    status,
    el("details", { class: "howto" }, el("summary", {}, "Add to Firefox"),
      el("ol", { class: "steps" },
        el("li", {}, "Turn on “Record the sites I use” above."),
        el("li", {}, "Press this button. Firefox opens and asks whether to add the extension.", el("div", { class: "toolbar" }, firefox)),
        el("li", {}, "Press “Add” in Firefox."))),
    el("details", { class: "howto" }, el("summary", {}, "Add to Chrome, Edge or Brave"),
      el("ol", { class: "steps" },
        el("li", {}, "Turn on “Record the sites I use” above."),
        el("li", {}, "Open the extension in the Chrome Web Store:",
          stores.length ? el("div", { class: "toolbar" }, stores) : el("p", { class: "muted" }, "Chrome, Edge and Brave were not found on this PC.")),
        el("li", {}, "Press “Add to Chrome” there and confirm. Edge may ask you to allow extensions from other stores first.")),
      el("p", { class: "muted" }, "Did you load the extension from a folder before? Remove that copy in the browser's extension list, so only the one from the store is left.")),
    el("div", { class: "settings-block" },
      el("label", { class: "field", for: "web-never" }, el("span", {}, "Never record these sites"), never),
      el("p", { class: "muted", id: "web-never-help" }, "One site per line, for example bank.example. Its subdomains are included. Time already recorded stays; you can hide it on the History page."),
      el("div", { class: "toolbar" }, save)),
  );
  if (firstStatus) paintStatus(firstStatus);
  else refreshStatus();
  pollWhileConnected(root, refreshStatus);
  return root;
}
