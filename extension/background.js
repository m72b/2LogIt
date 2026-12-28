// 2LogIt website tracking: tells the 2LogIt app on this PC the host name of
// the page in front ("example.com") and nothing else. Page titles, addresses,
// search terms and page contents never leave the browser, and private windows
// are never read. Without the app on this PC nothing is sent anywhere.

const api = globalThis.browser ?? globalThis.chrome;
const APP = "app.twologit.browser";
const REPEAT_MS = 20_000; // the app forgets a site it has not heard of for a minute
const RETRY_MS = 60_000;

let port = null;
let lastTry = 0;
let sent = null; // the host the app knows about
let check = 0;

function connect() {
  if (port) return true;
  if (Date.now() - lastTry < RETRY_MS) return false;
  lastTry = Date.now();
  const opened = api.runtime.connectNative(APP);
  opened.onDisconnect.addListener(() => {
    void api.runtime.lastError; // the app is not set up: try again later
    if (port === opened) {
      port = null;
      sent = null;
    }
  });
  port = opened;
  sent = undefined; // say something once, so the app shows "connected"
  return true;
}

async function hostInFront() {
  const windows = await api.windows.getAll();
  const front = windows.find((w) => w.focused);
  if (!front || front.incognito) return null;
  const [tab] = await api.tabs.query({ active: true, windowId: front.id });
  if (!tab?.url || tab.incognito) return null;
  const url = new URL(tab.url);
  return url.protocol === "https:" || url.protocol === "http:" ? url.hostname : null;
}

async function report(repeat) {
  const mine = ++check;
  const host = await hostInFront().catch(() => null);
  if (mine !== check || !connect()) return; // a newer check is running
  if (host === sent && !(repeat && host)) return;
  try {
    port.postMessage({ host });
    sent = host;
  } catch {
    port = null;
  }
}

// Focus can still be moving when the event arrives, so look again shortly after.
let again = null;
function changed() {
  report(false);
  clearTimeout(again);
  again = setTimeout(() => report(false), 400);
}

api.tabs.onActivated.addListener(changed);
api.tabs.onUpdated.addListener((_id, change) => {
  if (change.url) changed();
});
api.windows.onFocusChanged.addListener(changed);
api.runtime.onStartup.addListener(changed);
api.runtime.onInstalled.addListener(changed);
setInterval(() => {
  if (!port) report(false); // connects again, at most once a minute
  else if (sent) report(true);
}, REPEAT_MS);
changed();
