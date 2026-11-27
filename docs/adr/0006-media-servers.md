# ADR 0006: Media servers (Jellyfin, Plex) and the Stremio addon

Status: accepted (Feature 7b, backend). The dashboard UI is pending (another developer, against IPC protocol 6).

## Context

Much of the user's watching happens on other devices (a TV app, a phone) against their own Jellyfin or Plex server, or in Stremio on this PC (which does not report to Windows' media controls, see PROGRESS.md). Feature 7a records what this PC plays. 7b adds what the user's own servers see, without weakening the rules of 7a: only playing time, 30 s minimum, no titles of windows, no file paths, nothing sent anywhere except where the user explicitly points, idle CPU < 1 %, RAM <= 40 MB.

## Decision

### Architecture

* One thread `2logit-servers` with a current-thread tokio runtime (`crates/engine/src/servers/`): one connection task per enabled, signed-in server, the Stremio listener while it is on, history syncs, and the IPC requests (`MediaServerCommand`). Every task waits on a socket or a timer; the only timers are WebSocket keep-alives (30-45 s while connected), the reconnect backoff and an hourly check for due history syncs.
* Live sessions are not turned into spans here: the thread sends the full session list of a server to the media thread (`MediaControl::remote_sessions`), where Feature 7a's tracker applies the same rules (track = server session, only playing time, pause/resume, 30 s minimum, `superseded` / `stopped`, sleep). The tracker's open-span slot became global per item (kind + key): the same episode seen by a server and by Windows' media controls (the Plex app on this PC) opens one span; when one source stops while the other still plays, the other's span opens at that moment (`retry_blocked`, also fixing 7a's "second tab not added" limitation).
* Sources: `jellyfin.<id>` / `plex.<id>` (live, `local_observer`), `jellyfin.<id>.history` / `plex.<id>.history` (imported, `external_import`), `stremio`. Spans are stored on this PC's device row; the playback device is the new allow-listed metadata key `media_device` (a label like `Living Room (Jellyfin Android TV)`, max 100 chars, privacy-checked).
* Subjects use 7a's kinds and keys (`<show>|s01e02` under `tv_show`, `<title>|<year>`, `<artist>|<title>` under `artist`, other videos by title), so the views' union per group and day counts the same playback once across services. `media_daily` rows gained `services` / `devices`; `media_sessions` records `service` / `device`; `media_status.now_playing` `device`.
* Shutdown: the server thread stops first (it feeds the media provider), then providers -> reader -> writer -> pipe, as before. Open server spans end with `shutdown` like every other span.

### Network rules (`servers/net.rs`)

* Address policy: `https` anywhere; `http` only to loopback, RFC 1918, link-local, IPv6 ULA (fc00::/7), `localhost`, `*.local`. Names are resolved once, every resolved address must be local for `http`, and the connection goes to that address. User info, query, fragment and `..` are refused; the normalised `scheme://host[:port][/prefix]` is the only URL stored (`media_servers.base_url`).
* TLS: rustls with Windows' certificate verification (`rustls-platform-verifier`, ring crypto; no aws-lc / cmake). **No "accept invalid certificates" option.** For self-signed home servers we recommend plain `http` on the LAN (allowed) or trusting the server's CA in Windows (then the platform verifier accepts it); a per-server pinned-fingerprint opt-in could be added later if wanted (see Alternatives).
* No redirects (3xx is an error, also on the WebSocket handshake). One deadline per request (15 s default, 60 s for the history query), response heads <= 32 KiB, bodies capped per request (64 KiB .. 64 MiB), WebSocket messages <= 4 MiB / frames <= 1 MiB.
* Contacted hosts: the user's own servers; `plex.tv` only during Plex sign-in (create PIN, poll PIN, read the account); `v3-cinemeta.strem.io` only when the Cinemeta option is on. Nothing else.
* Error texts never contain the address, the path or a token.

### Secrets

* Jellyfin: the password typed once goes to `AuthenticateByName` in one request; it travels as `SecretString` (redacted `Debug`, zeroed on drop), the IPC frame buffers are zeroed after decoding / sending, and the HTTP request buffers are zeroed after writing. Only the access token and the user id are kept.
* Tokens are stored DPAPI-encrypted (`CryptProtectData`, current Windows user, `CRYPTPROTECT_UI_FORBIDDEN`, app-specific entropy) in `media_server_secrets`; never in `config.toml`, logs or IPC answers. They are decrypted only for a connection (held while it runs) or a request; DPAPI's output buffers are zeroed before `LocalFree`. A token refused by the server (401/403) is kept: the server shows `auth_failed` (status in the row, `signed_in` stays true) and the connection retries after ~5 min; only a second refusal at least 5 min after the first deletes the token (a one-off 401 from a reverse proxy or a restarting server does not cost the sign-in). A successful connection clears the state. Request bodies, header values, the WebSocket path/URL strings and HTTP response bodies are zeroed after use; `Response`'s `Debug` never prints a body; the Jellyfin password is serialised straight from borrowed strings (no intermediate copy). The WebSocket upgrade sends the token in a header (`Authorization` for Jellyfin, `X-Plex-Token` for Plex); the query forms (`?api_key=`, `?X-Plex-Token=`) are tried once only if a server refuses the header, and the form that worked is tried first on the next reconnect of that connection task. The copies inside the WebSocket library's request are not zeroed.
* One random client id (`app_meta.media_client_id`, not the device id) is presented to servers and plex.tv (Jellyfin `DeviceId` `2logit-<id>-<server>`, Plex `X-Plex-Client-Identifier`).

### Jellyfin

* Sign-in `POST /Users/AuthenticateByName` (`MediaBrowser Client="2LogIt", ...` authorization header). `GET /System/Info/Public` for the unauthenticated test.
* Live: `GET /Sessions` once, then the WebSocket `/socket?api_key=<token>&deviceId=...` (as documented by Jellyfin) plus the same `Authorization` header, `SessionsStart "0,1500"`; Jellyfin pushes `Sessions` on playback events (verified in its source: start, stop, progress, session events). We send `KeepAlive` at half the `ForceKeepAlive` interval (30 s default) and reconnect if nothing arrives for 4 intervals. Only sessions whose `UserId` equals the signed-in user count (ids compared without dashes, case-insensitive).
* History: only with the "Playback Reporting" plugin. Its whole API requires an administrator (`RequiresElevation`, verified in its source). `POST /user_usage_stats/submit_custom_query` with a fixed `SELECT ROWID, DateCreated, ItemId, ItemType, ItemName, DeviceName, ClientName, PlayDuration FROM PlaybackActivity WHERE UserId = '<32 hex>'` (the id is checked to be 32 hex digits, so nothing can be injected); 404 = not installed, 401/403 = not an administrator -> `history: unavailable` with a message, live only. Items are looked up (`/Users/<id>/Items?Ids=...`, 50 per request) for show / season / episode / year; deleted items fall back to the plugin's `Series - s01e02 - Title` name. `DateCreated` is the server's local time (plugin source): the query also selects `datetime(DateCreated, 'utc')`, so the server converts each play with its own historic time-zone rules (summer and winter both right, also for a Jellyfin in Docker running in UTC). Only for rows without that column: the server's current offset is read once per sync (`SELECT datetime('now','localtime'), datetime('now')`, rounded to 15 min); if it equals this PC's current offset (or cannot be read), this PC's historic rules are used, else that fixed offset; `history_message` says when a fallback was used. `PlayDuration` seconds -> `[start, start + duration]`, `imported_estimated`, confidence `estimated`; plays < 30 s or > 24 h skipped. External id `jf:<rowid>` (stable when a time zone changes). The query is paged newest first (`ROWID < n ORDER BY ROWID DESC LIMIT 2000`, 4 MiB per page, typed decoding), each page is turned into plays at once and only one description per item is kept; beyond 200 000 rows the oldest are left out.

### Plex

* "Sign in with Plex": `POST plex.tv/api/v2/pins?strong=true` -> the dashboard opens `https://app.plex.tv/auth#?clientID=...&code=...` (its own command checks that prefix and the allowed characters; nothing from the page is opened) -> the UI polls `plex_pin_poll` every 2 s (the engine contacts plex.tv at most once per 0.9 s per PIN; PINs expire after Plex's `expiresIn`, 60..1800 s). Granted -> `GET plex.tv/api/v2/user` for the account id and user name, then `GET /status/sessions` on the user's server with the new token: 401/403 refuses the sign-in before anything is stored ("Only the server owner's account can be tracked"). Each of these steps has an 8 s deadline, so a poll answers within the IPC timeout; the server identity is read later by the history sync. Pasted tokens (fallback) are checked for `[A-Za-z0-9_-]{8,256}` and handled the same way.
* Live: the server's WebSocket `/:/websockets/notifications?X-Plex-Token=...`; a `PlaySessionStateNotification` with a new session or a changed state triggers one `GET /status/sessions` 400 ms later (progress notifications with an unchanged state are ignored). WebSocket ping every 45 s. Sessions count if `User.id` is the account's plex.tv id or `1` (the server owner; only the owner may read `/status/sessions`). Device label = `Player.title (Player.product)`.
* History: `/status/sessions/history/all` (newest first, 500 per page, at most 200 pages, 8 MiB per page, typed decoding; each page is turned into plays at once), plays of the account (`accountID` as above), lengths from `/library/metadata/<ids>` (50 per request, only a description per item kept); subjects and metadata of repeated items are shared (`items::Interner`, `MirrorItem` holds `Arc`s); a play is `[viewedAt - length, viewedAt]`, estimated. Deleted items without a length are skipped (counted as invalid). External id `plex:<history id>:<viewedAt>`.

### History import (mirror)

`twologit_storage::media_servers::apply_history_sync`, one IMMEDIATE transaction, reusing Feature 6's `import_hidden` / `sync_state` and guard rules: new plays inserted; plays gone from the server hidden through the correction (user corrections kept), shown again when they return. Media-specific: (1) servers prune old history themselves, so only plays starting at or after the oldest play the server still returns can be hidden (`imports::plan_mirror_since`); (2) a play overlapping a live span of the same item from the same server is not imported (`last_skipped_live`). Guard (nothing applied, `pending_guard_warning`, `media_server_accept_changes` applies once): another server identity at the address (Jellyfin server id / Plex machine identifier), an empty history while plays were imported, or > 30 % and > 3 shown plays to hide. Triggers: after a (re)connect if the last automatic sync is older than 12 h, the hourly check, `media_server_sync_now` (at most once per 5 s), `accept_changes`.

### Stremio addon (`servers/stremio.rs`)

* `[stremio] enabled = false, port = 47710, cinemeta = false` in `config.toml` (applied live; 1024..=65535). The listener binds `127.0.0.1:<port>` only (refuses non-loopback peers), runs only while the engine runs and the option is on, serves at most 16 connections at once, 5 s to send the request, heads <= 8 KiB (431), `Host` must be `127.0.0.1:<port>` or `localhost:<port>` (421 otherwise: DNS rebinding), only `GET` / `OPTIONS` (405). On resume after sleep the current Stremio state is sent to the media tracker again (it drops server sessions at suspend).
* Manifest: `id app.twologit.watchlog`, `resources: ["player"]`, `types: ["movie","series"]`, `idPrefixes: ["tt"]`, `catalogs: []` — no catalogs, streams, meta or subtitles. CORS on every route (`Access-Control-Allow-Origin: *`, methods, headers) plus `Access-Control-Allow-Private-Network: true` (Chromium's private-network preflight for a public origin calling 127.0.0.1).
* `/player/{movie|series}/{videoID}/{extraArgs}.json`, percent-decoded strictly (ASCII only): `tt` + 1..10 digits, episodes `tt..:<season 0..1000>:<episode 0..100000>`, `action=start|pause|stop`, `currentTime` / `duration` digits <= 10 days, at most 8 pairs; anything else 404. Browser requests (with `Sec-Fetch-*` headers) must come from `https://*.strem.io` / `https://*.stremio.com` or `http://127.0.0.1|localhost` (403 otherwise), so another web page cannot forge events; local programs can (accepted risk: at worst a fake watch record).
* Stremio sends no heartbeat: a playing item ends on its own at `now + (duration - currentTime) + 2 min` (4 h if unknown), a paused one after 6 h; `stop` ends it. One track (`player`), source `stremio`, device none.
* Names: without Cinemeta items are keyed `imdb:tt...` (`imdb:tt...|s01e02` under show `imdb:tt...`) and named by the id; the user can rename via the subject edit. With the opt-in Cinemeta lookup (`/meta/{movie|series}/{tt}.json`, only the id is sent, 4 s budget, 16 MiB cap) the item gets 7a's keys (`<title>|<year>`, `<show>|s01e02`) and merges with other sources; results (also "not found", retried after 7 days) are cached in `media_title_cache`. A failed lookup is not retried until the Stremio settings change or the engine restarts.
* If no player events ever arrive, nothing changes: 7a's application tracking of `stremio-shell-ng.exe` stays as it is.

### Storage (migration 0004)

`media_servers` (AUTOINCREMENT so ids and their sources are never reused; kind `jellyfin|plex|stremio` — `stremio` reserved, Stremio's settings live in `config.toml`; base URL CHECKed for scheme and no `?#@ `; status `signed_out|signed_in|auth_failed`; history `unknown|available|unavailable`; server identity), `media_server_secrets` (DPAPI blobs 16..8192 bytes, cascade delete), `media_title_cache` (IMDb id CHECKed `tt` + digits). All STRICT. Removing a server keeps its recorded playback and deletes its token and sync state.

### IPC (protocol 6)

Documented in `crates/ipc/src/protocol.rs`. Network requests (`test`, sign-ins, PIN, sync) get a 35 s timeout on both sides (`Request::is_network`), the rest the usual limits.

## Alternatives considered

* **Polling `/Sessions` / `/status/sessions`**: rejected; both servers push events over their WebSocket.
* **reqwest / hyper**: more code and features than needed (proxies, HTTP/2, redirects to disable); reqwest 0.13 defaults to aws-lc (cmake/NASM on Windows). A ~300-line HTTP/1.1 client on tokio + rustls gives exact control over policy, caps and zeroing.
* **Accept-invalid-certificates switch**: rejected (a token would go to anyone on the path). Possible later: per-server opt-in pinning of one certificate fingerprint shown to the user (trust on first use).
* **Tokens in `config.toml` or Windows Credential Manager**: config is plain text; Credential Manager would also work but DPAPI blobs in the database keep add/remove transactional.
* **Recording server sessions directly as spans** (bypassing the media tracker): would duplicate 7a's rules and could not de-duplicate against the media controls live.
* **Full mirror of server history** (hide everything that disappeared): servers prune old history, which would slowly hide real plays.
* **Spans on a device row per playback device**: the writer's checkpoint / sleep handling is per local device; a label in metadata is enough for the views.

## Consequences

* Engine: + thread `2logit-servers` (always started; idle while nothing is configured: one wake per hour); exe 3.96 -> 6.27 MB (rustls, ring, tungstenite, platform verifier). Working set measured in PROGRESS.md.
* Owner-only Plex (only the server owner can read sessions and history); Jellyfin history needs the plugin and an administrator account.
* Stremio's `player` resource is unverified at runtime (see PROGRESS.md).
