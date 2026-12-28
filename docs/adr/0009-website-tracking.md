# ADR 0009: Website tracking (Feature 5)

Status: **Accepted and built** (0.5.0). Approved by the owner on 2026-12-28. Setup: [guide](../guides/website-tracking.md).

## Why it needs a decision

The engine sees that a browser is in front, not which site is open. Knowing the site means adding something to the browser that can read the address of every tab. That is the most private data 2LogIt would handle, so the boundary is set before any code is written.

## Decision

* A small extension for Firefox, Chrome, Edge and other Chromium browsers (`extension/`, one script, two manifests). It reads the address of the active tab, keeps only the host name (`github.com`), and drops the rest **inside the browser**. Page titles, full addresses, search terms and page contents never leave it.
* The extension talks to 2LogIt through the browser's native messaging, not through a local port. The browser starts the helper itself and only for the extension ids we list, so no web page can send false activity.
* The engine records `web_active` for the site in front while the browser is in front and the user is not idle. The data model, totals, Reports and History already support this kind.
* Off by default, with a list of sites that are never recorded.
* Private windows are not recorded. Browsers keep extensions out of them unless the user allows it, and the extension also ignores them.
* `web_open` (sites open in background tabs) is not recorded: it says little and reveals a lot.

## Alternatives

| Option | Why not |
| --- | --- |
| Read the address bar through Windows accessibility | No extension needed, but it reads the full address, breaks with browser updates and costs CPU |
| Read the window title | Titles contain page contents, which 2LogIt promises never to store |
| Local HTTP port, as for Stremio | Every page and program on the PC can reach it, so it needs pairing and stays the weaker choice |
| Read the browser's history file | No durations, and full addresses |

## How it works

* `extension/background.js` finds the focused window's active tab, takes the host name of an `http(s)` address and sends `{"host": "…"}` or `{"host": null}`. While a site is in front it repeats the message every 20 s.
* The browser starts `<data>\browser\2logit-browser.exe`, a copy of the engine executable (so a browser never blocks an update of the installed file), with the extension's id as argument. That is the helper mode (`crates/engine/src/browser_host.rs`): it reads strict messages of at most 1 KiB, finds the browser's executable name from its parent process and passes the host to the engine's pipe (`report_site`, protocol 12). It writes no file and no log and does not start the engine. It ends when the browser closes the connection, when the engine cannot be reached and when tracking is off; the extension tries again at most once a minute.
* The application tracker owns the spans: `web_active` exists only inside the open `app_foreground` span of that browser, so idle, lock, sleep and exit end it at the same moment. A report counts for 65 s, so a removed extension cannot leave a site open. With several profiles, the site that changed last counts.
* Sites are stored without a leading `www.`. IP addresses, `localhost` and names without a dot are not recorded.
* `[web] enabled` (off) and `never` (sites with their subdomains) in `config.toml`. A site excluded under Subjects is not recorded either.
* Turning it on in the dashboard writes the extension to `<data>\browser` and registers the helper under `HKCU\Software\{Google\Chrome, Microsoft\Edge, BraveSoftware\Brave-Browser, Mozilla}\NativeMessagingHosts\app.twologit.browser`. Turning it off stops the engine from recording, then removes the registration. Uninstalling 2LogIt while it is on leaves the registration behind; it then points to nothing useful.

## Installing the extension

* Chromium browsers: loaded by hand in developer mode. The `key` in the manifest fixes the id; its private half was never stored. A store version would get its own id, to be added to the list.
* Firefox: temporary until the owner has a copy signed by Mozilla ("On your own", not listed). The manifest declares `browsingActivity` as collected data because the host name leaves the browser, although it stays on the PC.
