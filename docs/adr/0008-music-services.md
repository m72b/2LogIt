# ADR 0008: Live music services (Spotify, Last.fm)

Status: accepted (Feature 8b, backend). The dashboard UI and the user guides are pending (another developer, against IPC protocol 8). Trakt is Feature 8c.

## Context

Much listening happens on phones, speakers and other PCs, which 7a (this PC's media controls) cannot see. 8a imports Spotify's history files, but only on request and months late. 8b adds two live sources: Spotify's Web API (`recently-played`, for Spotify Premium users who can create a developer app) and Last.fm scrobbles (for everyone; Spotify, phones and most players can scrobble to Last.fm). Rules of 7a-8a stay: only artist / track / album / times / duration are kept, nothing is sent anywhere except the two services the user connects, secrets encrypted, idle CPU < 1 %, RAM <= 40 MB.

Decisions taken with the owner before the work: each user creates their **own** Spotify app and pastes its Client ID, and enters their **own** Last.fm API key (decision 2; no 2LogIt-wide keys or quotas); Spotify live wins over Last.fm for the same play, and plays recorded live on this PC win over both (decision 6); Last.fm durations come from `track.getInfo`, else the gap to the next scrobble (decision 3); polling every 30 minutes, no `currently-playing`.

## Decision

### Architecture (`crates/engine/src/music/`)

* One thread `2logit-music` with a current-thread tokio runtime: one **worker task per enabled account with a secret**, the Spotify sign-ins, the IPC requests (`MusicServiceCommand`). A worker syncs at once (engine start, sign-in, enable, configure, resume from sleep, "Sync now") and then sleeps `sync_every` (30 min). While idle nothing wakes besides those timers; with no account the thread only waits on its channel.
* Plays are written through the single writer in short IMMEDIATE transactions (`twologit_storage::music_services::apply_plays`), **together with the account's position** (Spotify cursor, Last.fm backfill page), so an interrupted sync resumes exactly where it stopped. A play is stored once per `(source, external_id)`.
* Shutdown: imports -> media servers -> **music services** -> providers -> Game Lobby -> reader -> writer -> pipe. Aborting a worker never leaves half a batch (one transaction per batch).

### Storage (migration 0006)

* `media_servers` (7b) was **not** reused: its rows require a server address (`CHECK ((kind = 'stremio') = (base_url IS NULL))`), its `kind` CHECK cannot be widened without rebuilding the table, and its history columns (identity, availability, mirror) do not apply. Sibling tables instead:
  * `music_services` (AUTOINCREMENT: ids and sources never reused): kind `spotify|lastfm`, display name, `client_id` (Spotify, 32 lowercase hex, CHECKed; public, not a secret), `username` (Last.fm, `[A-Za-z0-9_.-]{2,64}`), `account_id` (a SHA-256 fingerprint of the Spotify account id, never the id itself; detects "another account on this entry"), `account_name` (Spotify display name, shown in the UI), enabled, status `signed_out|signed_in|auth_failed`, cursor, backfill position (`backfill_to_s`, `backfill_page`, `backfill_pages`, `backfill_next_ms`, `backfill_done`), last attempt / success / error, counts JSON. CHECKs tie `client_id` to Spotify and `username` to Last.fm.
  * `music_service_secrets`: DPAPI blobs (16..8192 bytes, cascade delete). Spotify: `{"r": refresh token, "a": access token, "e": expiry}` as JSON inside the blob; Last.fm: the API key.
  * `music_replaced` (review fix): plays hidden because a better copy of the same play exists. The hide itself is the usual `import_hidden` row plus an exclusion correction; this mark makes it a *replacement*, re-checked whenever a better copy may have gone (an 8a import removed).
  * `music_track_lengths` (WITHOUT ROWID): Last.fm track length by `music_track` canonical key, `NULL` = Last.fm does not know it.
* Sources: `spotify.live.<id>` and `lastfm.<id>` (`external_import`, label `Spotify (<name>)` / `Last.fm (<name>)`), service `spotify` / `lastfm` in the views (`service_of` = first dot segment). Spans: `media_playback`, `imported_estimated`, device = this PC (as in 8a, until Feature 9 knows devices). Subjects use 7a's keys: `music_track` `<artist>|<title>` under `artist`; metadata `album`, `media_length_ms`, Spotify `store_id` `spotify:track:<id>`.
* Removing an account deletes its secret and position; its plays stay under its source (as in 7b).

### Who wins for the same play

Same subject (kind + key), overlapping by at least half of the shorter play (8a's `mostly_overlaps`; touching plays are a repeat, not a duplicate). Checked in `apply_plays` and in 8a's `apply_play_batch`:

| New play from | Overlaps a shown play of | Result |
| --- | --- | --- |
| any service | live tracking on this PC (`local_observer`, incl. Windows' "A, B" artist form) | skipped (`skipped_live`) |
| Spotify live | another `spotify.live.*` | skipped (`skipped_duplicate`) |
| Spotify live | `spotify.import` | stored **hidden** as a replacement (`skipped_duplicate`; first stored Spotify copy wins, as between 8a's two formats), shown again if the import is removed |
| Spotify live | `lastfm.*` | stored; the Last.fm copy is **hidden** as a replacement (`import_hidden` + exclusion correction + `music_replaced`, user corrections kept; `replaced`) |
| Last.fm | Spotify live or another Last.fm account | skipped (`skipped_duplicate`) |
| Last.fm | `spotify.import` | stored hidden as a replacement (`skipped_duplicate`), shown again if the import is removed |
| 8a file import | `spotify.live.*` | `already_present` (first stored Spotify copy wins) |
| 8a file import | `lastfm.*` | stored; the Last.fm copy is hidden as a replacement (`replaced_lastfm`) |

"Skip, not trim" as in 8a. A hidden copy stays stored (a re-read finds its external id and does not bring it back). **Removing an import** (review finding 1): after its plays are deleted, every replaced play in the import's window is checked again (`music_services::recheck_replaced`) and shown only if no shown Spotify copy covers it any more, e.g. not while a newer export still contains the play; Spotify live plays are checked before Last.fm plays, so a Spotify live play shown again keeps the Last.fm copy hidden. Copies that lose only to a *removable* source (the import) are stored hidden rather than skipped, so removing the import never loses them (review nit 3); copies losing to Spotify live (never deleted) are skipped.

### Spotify (`music/spotify.rs`)

* **Sign-in** uses Authorization Code with PKCE (RFC 7636, S256). The verifier uses 48 CSPRNG bytes (`BCryptGenRandom`) and `state` uses 24 CSPRNG bytes. The engine binds a one-shot listener on `127.0.0.1:47821` during sign-in. Users register exactly `http://127.0.0.1:47821/2logit/spotify/callback`. Spotify's dashboard rejected the earlier portless URL even though Spotify's documentation describes support for dynamic loopback ports.
* Listener rules: binds 127.0.0.1 only and drops non-loopback peers; at most 32 connections at once (beyond that a `503` page asks to reload instead of a reset, so the real callback is never lost), accept errors back off 50 ms; 3 s to send the request head, head <= 8 KiB; only `GET` (405), `Host` must be `127.0.0.1:<port>` (421: DNS rebinding), only the callback path (404); `state` compared in constant time (400 for a wrong one: **the sign-in goes on**, so a forged request from another page cannot end it); `code` must be URL-safe and <= 2048 characters. The first valid answer (a code, or `error=access_denied` -> `denied`) gets a static page ("you can close this tab"; `no-store`, `nosniff`, `no-referrer`, CSP `default-src 'none'`), and the listener is **closed**: a second answer cannot connect. No answer within 5 minutes -> `expired`, listener closed. One sign-in per account at a time (a new start cancels the old one).
* Code exchange `POST https://accounts.spotify.com/api/token` (`application/x-www-form-urlencoded`: `grant_type=authorization_code`, `code`, `redirect_uri`, `client_id`, `code_verifier`; no client secret), then `GET https://api.spotify.com/v1/me` for `id` and `display_name` only (Spotify no longer returns country / email / product to such apps since Feb 2026, and 2LogIt would not keep them). Another account than the one the entry was used with is refused (`conflict`; remove and add again). Tokens are stored DPAPI-encrypted; the request body, the token answer and the token structs are zeroed after use.
* **Refresh**: one minute before expiry or after a 401 (`grant_type=refresh_token`, `refresh_token`, `client_id`); a new refresh token in the answer replaces the old one (rotation). Refreshes of one account are serialised (a per-account async lock) and always start from the stored tokens (a sync and a "Test" at once cannot use an already rotated refresh token). The load / refresh / store runs as **its own task holding that lock** (review finding 2): a worker aborted while it waits (switch-off, restart, removal) cannot drop a rotated refresh token between Spotify's answer and the database, and shutdown waits (bounded) for such a task; a failed store is logged. Storing a new sign-in takes the same lock, so a late refresh of the old sign-in cannot overwrite it. Renaming an account does not restart its worker. A refused refresh / token (`invalid_grant`, 400/401): `auth_failed` with the tokens kept and a retry every 5 min; they are forgotten only after **3 refusals spread over at least 30 minutes** (review nit 1: an outage answering 400/401 for a few minutes does not cost the sign-in).
* **Polling**: `GET /v1/me/player/recently-played?limit=50[&after=<cursor ms>]` (scope `user-read-recently-played`; max 50; podcasts are not in this list). The cursor is the newest `played_at` seen. Only 50 plays per poll: more than 50 tracks within 30 minutes would lose the oldest (then a "Sync now" sooner helps; the 8a file import fills gaps).
* **Times**: Spotify's reference only says `played_at` is "the date and time the track was played"; it is treated as the **end** of the play (the time Spotify logs it; observed behaviour documented widely, and the brief's assumption). Start = `played_at - duration_ms`, but never before the previous play's end (also across polls: the cursor), so a skipped track counts only the time it could have played; plays < 30 s after that are skipped (`last_skipped_short`). Confidence `high`.
* External id `spl:<played_at ms>:<track id>` (or `spl:<ms>:h<hash>` for local files without id).
* **Errors**: 403 -> "add this account under User Management of your Spotify app; the app owner needs Premium" (kept signed in, retried next poll); 429 -> `rate_limited` until `Retry-After` (default 60 s, cap 24 h), `quota_exceeded` when the body says `QUOTA_EXCEEDED`; no request before that time even on "Sync now" or resume.

### Last.fm (`music/lastfm.rs`)

* Only `https://ws.audioscrobbler.com/2.0/?method=...&api_key=...&format=json`. No authentication besides the user's API key; the user name is the public profile.
* **Backfill** of the whole history once, **newest first**, pages of 200 with a **fixed upper bound** `to = <first sync time>` (so page numbers stay stable while new scrobbles arrive), resumable: page number, total pages and the start of the oldest scrobble read so far (the "next scrobble" of the next page's newest one) are stored with each page's plays.
* **Incremental** every 30 min: `from = cursor - 3 days` (the cursor is the newest stored scrobble; late scrobbles from offline phones arrive with their real, older time; Last.fm does not document whether `from` includes its bound), but never before the backfill window while the backfill runs. Read twice = recognised by the external id `lfm:<uts>:<hash of the item key>`. The incremental runs before the backfill pages in each sync, so new music shows up first.
* **Durations** (estimated): each distinct track is looked up once with `track.getInfo` (`artist`, `track`, `autocorrect=0`; `duration` in ms; 0 / missing / error 6 = unknown) before its page is stored, cached in `music_track_lengths` (also "unknown"), so an interrupted backfill never asks again. A scrobble's time is its **start**; duration = min(track length, gap to the next scrobble); without a length the gap, capped at 10 min; the newest scrobble without a next one: min(length or 10 min, now - start). Plays < 30 s are skipped.
* **Pages**: the backfill is done only when the page read is the last one Last.fm reports (`page >= totalPages`). A page with no entry at all before the last page is treated as a temporary error (retried with backoff; if it stays empty the pass ends with an error and the next one reads the same page again; review finding 4); a page whose entries are all unusable is passed (counted invalid), or it would block forever. The incremental read follows the same rule.
* **Rate limits / errors**: all Last.fm requests of all accounts go through one throttle (>= 1 s apart). Error 29 (rate limit) -> wait 60 s, doubling, up to 5 times; 11 / 16 / 8 / 5xx / network -> 5 s, doubling, 3 times; then the sync ends with the error and the next one continues at the same page. 10 / 26 (invalid / suspended key) -> `auth_failed` (a plain HTTP 403 without Last.fm's error object is temporary, review nit 9), the key is kept until the user enters a new one (`configure_music_service`); 6 on `getRecentTracks` -> "Last.fm does not know this user name"; 17 -> "this profile hides its recent listening".
* **HTTP caching**: the incremental request honours `Cache-Control: max-age` (capped at 1 h; `no-store` / `no-cache` disable it) and revalidates with `If-None-Match` / `If-Modified-Since`; `304` = nothing new. The cache key is a hash (the request contains the API key). Validators are collected per pass and **applied only after the whole incremental pass was stored** (review finding 3); a failed pass drops them, so the next pass reads the content again instead of getting "not modified". (`net::send_any` returns a 304 as an answer, not as a redirect.)
* **Usage cap** (Last.fm API terms: stored Last.fm data limited to 100 MB): before every page the estimate of all Last.fm-sourced rows (`lastfm_stored_bytes`: per play 160 bytes overhead + external id + metadata + item name, plus the length cache; an over-estimate) is checked against **90 MB**; at the cap the import stops with state `capped` and the message "Stopped importing from Last.fm: the stored Last.fm data reached about 90 MB (Last.fm's terms allow 100 MB)". 100 000 scrobbles are about 25 MB by this estimate (measured).
* **Now playing**: the `nowplaying="true"` entry of the incremental read is shown in the account record and in `media_status.now_playing` (`detection: "lastfm"`, `device: "Last.fm"`, `counted: false`) for at most 10 minutes, and never stored; it is stored when it appears later as a dated scrobble.
* ToS: non-commercial use; the UI must credit Last.fm ("powered by AudioScrobbler" with a link to last.fm) wherever Last.fm data is shown.

### Network rules

* Fixed hosts only: `https://accounts.spotify.com`, `https://api.spotify.com`, `https://ws.audioscrobbler.com`. They are `MusicConfig` fields set in code (tests point them at local fakes); nothing in IPC or `config.toml` can change them. 7b's client (`servers/net.rs`): TLS verified by Windows, **no redirects** (3xx = error), one total deadline per request (15 s Spotify, 20 s Last.fm), response heads <= 32 KiB, bodies <= 64 KiB (token) / 2 MiB (Spotify API) / 8 MiB (a Last.fm page) / 1 MiB (`getInfo`). `net::send_any` was added (returns error statuses with their body for `Retry-After` and Last.fm's error object), and `Response` now keeps a few headers (`retry-after`, `cache-control`, `expires`, `etag`, `last-modified`, `date`, `age`).
* The dashboard opens only `https://accounts.spotify.com/authorize?` followed by query characters (`is_spotify_auth_url`), exactly like the Plex PIN page.

### Privacy

Stored: artist, track, album, start / end, duration, Spotify track id (`store_id`); account display name (Spotify) and profile name (Last.fm) for the UI. Not stored: device ids, IPs, emails, country, product, the Spotify account id (only a hash), playlist / context URIs, images, URLs, Last.fm `mbid`s. Logs carry the account id (number), kind and counts only: never tokens, keys, codes, user names or titles. Error texts never contain addresses, tokens or keys. Secrets: DPAPI with 7b's entropy (`servers/secret.rs`); `SecretString` everywhere in memory; HTTP request paths, headers and bodies zeroed after sending, including the temporary strings of form encoding and the request target (which holds the Last.fm key).

### IPC (protocol 8)

Documented in `crates/ipc/src/protocol.rs`. `list_music_services`, `add_music_service`, `remove_music_service`, `set_music_service_enabled`, `configure_music_service`, `spotify_sign_in_start`, `spotify_sign_in_poll`, `test_music_service`, `music_service_sync_now` (waits up to 3 s; at most once per 5 s), `music_service_status`. `test_music_service` and `music_service_sync_now` get the 35 s network timeout. Tauri commands with the same names; `spotify_sign_in_start` opens the authorization page itself.

Spotify sign-in as the UI drives it: (1) `spotify_sign_in_start {service_id}` -> `{sign_in_id, auth_url, redirect_uri, expires_utc_ms}` and the browser opens; (2) poll `spotify_sign_in_poll {service_id, sign_in_id}` every 1-2 s until `state` is not `waiting`: `granted` (with the updated record; the first sync starts at once), `denied`, `expired` (5 min, or unknown id), `failed` (`message`, e.g. wrong Client ID, another account).

## Facts for the setup guides

Spotify (needs Spotify Premium on the account that owns the app; verified facts from Spotify's docs, Nov 2026, except where marked):

1. Open https://developer.spotify.com/dashboard, log in with the Spotify account, choose **Create app**.
2. App name and description: anything (e.g. "2LogIt", "My listening history"). The description is shown on Spotify's consent page.
3. **Redirect URI** is `http://127.0.0.1:47821/2logit/spotify/callback`. 2LogIt shows it in `redirect_uri` of the account record.
4. If the form asks which APIs the app uses, choose **Web API** (field name not confirmed from the docs; check the current dashboard when writing the guide). Accept the Developer Terms, save.
5. Open the app's settings: copy the **Client ID** (32 characters) into 2LogIt. 2LogIt does **not** need the Client secret; never paste it anywhere.
6. Development Mode: the app works only for the app owner plus up to 5 users added under the app's **User Management** (name + the Spotify account's email); the app owner must keep an active Premium subscription. A 403 from Spotify means the account is not on that list.
7. Scope 2LogIt asks for: `user-read-recently-played` only ("Access your recently played items"). Sign in once in the browser; 2LogIt syncs every 30 minutes (only the last 50 tracks are available from Spotify at any time; podcasts are not included).

Last.fm (for everyone; connect Spotify or the music app to Last.fm to scrobble):

1. Create an API account at https://www.last.fm/api/account/create while logged in to Last.fm. Fields (from Last.fm's form; the page could not be fetched automatically, check when writing the guide): contact email, **application name** (e.g. "2LogIt personal"), application description, callback URL (leave empty), application homepage (optional). Non-commercial personal use.
2. Last.fm shows an **API key** and a **shared secret**: 2LogIt needs only the API key (32 characters). The shared secret is not needed.
3. Enter the Last.fm **user name** (the public profile name) and the API key in 2LogIt. The profile must not hide its recent listening (Last.fm privacy setting "Hide recent listening information" off).
4. The first sync imports the whole history (page after page, gently: about one request per second plus one per distinct track for its length, so a large history takes hours; progress in `backfill`), then new scrobbles every 30 minutes. Stored Last.fm data stops at about 90 MB (Last.fm's limit is 100 MB).
5. The UI must show "powered by AudioScrobbler" with a link to Last.fm next to Last.fm data.

## Alternatives considered

* **Reusing `media_servers`**: needs a table rebuild for the kind CHECK and a nullable address; its history / identity / mirror columns do not fit. Rejected for a small sibling table.
* **One 2LogIt Spotify app / Last.fm key for all users**: Spotify's Development Mode limits an app to 5 allow-listed users and a shared quota; a shared Last.fm key would put every user's traffic and the 100 MB cap on one key. Rejected by decision 2.
* **A dynamic loopback port** depends on Spotify accepting a portless registration. The fixed port matches the registered URL and can be used by one sign-in at a time.
* **`currently-playing` polling** for live Spotify sessions: much more traffic for little gain (decision: skip).
* **Inserting Last.fm plays first and correcting their ends after `getInfo`**: faster first results, but rewrites stored spans and needs to track which ends were guessed. Rejected for "look up, then store", resumable through the length cache.
* **Mirroring Last.fm deletions**: would need re-reading the whole history; deleted scrobbles stay (the user can exclude them).
* **Oldest-first backfill**: Last.fm pages are newest first; reading backwards needs the page count first and new scrobbles shift pages; newest-first with a fixed `to` is stable and shows recent music first.

## Consequences

* Engine: + thread `2logit-music` (always started; idle without accounts), no new crates (sha2, httparse, rustls already present).
* Measured (PROGRESS.md): a 100 000-scrobble backfill with 5 000 distinct tracks from a fake Last.fm server without request spacing takes 10.1 s and raises the test process's working set from 24.3 MB to a 37.0 MB peak (34.2 MB after; the fake server and the IPC client are in the same process). With the production spacing (1 s) the same history needs ~5 500 requests, i.e. about 1.5 hours.
* Limitations: at most 50 Spotify plays per poll; `played_at` taken as the end of the play (not stated by Spotify's docs); Last.fm plays are estimates; deleted scrobbles are not hidden; Last.fm plays are stored on this PC's device row; a very large Last.fm history takes hours to backfill at one request per second.
