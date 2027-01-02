//! Wire messages. Every message is a JSON object whose `"type"` field names
//! the variant (snake_case); the variant's fields sit beside it, e.g.
//! `{"type":"list_spans","kind":"app_foreground","limit":100,"offset":0}`.
//!
//! The data records (`SpanRecord`, `Totals`, ...) are defined in
//! `twologit_core::query` and re-exported as [`crate::model`]; their
//! field-level documentation is the reference for the dashboard.
//!
//! Version history:
//! * 1: `hello`, `ping`, `get_status`, `shutdown`.
//! * 2: read-only data inspection (`get_db_info`, `list_devices`,
//!   `list_sources`, `list_categories`, `list_subjects`, `list_spans`,
//!   `get_span`, `get_totals`) and the error codes `not_found`,
//!   `unavailable`, `response_too_large`, `internal`.
//! * 3: the first write requests and settings (Feature 3):
//!   - `{"type":"set_subject_excluded","subject_id":12,"excluded":true}`
//!     -> `{"type":"subject", ...SubjectRecord}` (the updated subject).
//!     Excluding an application also stops tracking it immediately (its
//!     open spans end with reason `user_edit`); its history is already left
//!     out of totals. `not_found` if the subject does not exist.
//!   - `{"type":"get_settings"}` -> `{"type":"settings", ...Settings}`.
//!   - `{"type":"set_settings","idle_threshold_secs":300}` -> the new
//!     `settings`. Validated (`bad_request` outside
//!     `idle_threshold_min_secs..=idle_threshold_max_secs`), written
//!     atomically to `config.toml` and applied without a restart.
//!     `internal` if the config file could not be written (e.g. the user
//!     left it invalid); nothing changes then.
//!   - the `records` (`SubjectRecord`, `Settings`) are in `twologit_core::query`.
//! * 4: game tracking (Feature 6). Records (`GameCandidateRecord`,
//!   `CandidateAnswer`, `GameSummary`, `GameDayRow`, `GamesDaily`,
//!   `GamesSettings`, `GameLobbyStatus`, `GameLobbyCounts`) are in
//!   `twologit_core::query` with field docs. Durations are milliseconds.
//!   New error code `conflict`.
//!
//!   Reads (reader thread, 10 s timeout):
//!
//!   - `{"type":"list_game_candidates"}` -> `{"type":"game_candidates",
//!     "items":[GameCandidateRecord...]}`: pending candidates, newest first
//!     (id, exe_name, suggested_name, signal `fullscreen`|`game_folder`,
//!     first_seen_utc_ms, provisional_ms, provisional_sessions, ...).
//!   - `{"type":"list_games","search":"ring","limit":50,"offset":0}` ->
//!     `{"type":"games", ...Page<GameSummary>}`: per game total_ms (union
//!     across sources), active_ms (foreground of its executables),
//!     session_count, first/last played, playing_now, sources, executables;
//!     most recently played first.
//!   - `{"type":"games_daily","from_ms":..,"to_ms":..,"subject_id":null}`
//!     -> `{"type":"games_daily","from_ms":..,"to_ms":..,"rows":[GameDayRow
//!     {local_date:"2026-11-27",subject_id,name,total_ms,active_ms,
//!     session_count,sources}],"truncated":false}`: one row per game per
//!     local day (newest day first); at most 400 days (`bad_request`).
//!
//!   Writes / settings (engine, 10 s timeout):
//!
//!   - `{"type":"answer_game_candidate","candidate_id":3,"answer":
//!     {"kind":"game","name":"Elden Ring"}}` (or `{"kind":"not_game"}`,
//!     `{"kind":"same_as","game_subject_id":42}`) -> `{"type":
//!     "game_candidate", ...GameCandidateRecord}` (the answered candidate).
//!     `not_found`, `conflict` (already answered), `bad_request` (bad name or
//!     target).
//!   - `{"type":"mark_as_game","subject_id":12,"name":"Celeste"}` (name
//!     optional) -> `{"type":"subject", ...SubjectRecord}` of the game.
//!     `subject_id` must be an application.
//!   - `{"type":"unmark_game","subject_id":12}` (an application or a game)
//!     -> `subject` (the subject given). Sessions recorded so far stay.
//!   - `{"type":"get_games_settings"}` / `{"type":"set_games_settings",
//!     "source":"engine"|"gamelobby"}` -> `{"type":"games_settings",
//!     "source":"engine"}`. Applied live and written to `config.toml`.
//!   - `{"type":"gamelobby_status"}`, `{"type":"gamelobby_sync_now"}`,
//!     `{"type":"gamelobby_accept_changes"}` -> `{"type":"gamelobby_status",
//!     ...GameLobbyStatus}`. `sync_now` / `accept_changes` wait up to 3 s for
//!     the sync and then answer with the status at that moment (`syncing`
//!     true if it is still running). `accept_changes` applies a sync held
//!     back by the mass-change guard (`pending_guard_warning`).
//! * 5: media tracking (Feature 7a). Records (`MediaType`,
//!   `MediaDailyQuery`, `MediaDayRow`, `MediaDaily`, `MediaSessionsQuery`,
//!   `MediaSessionRecord`, `MediaSettings`, `MediaStatus`,
//!   `MediaNowPlaying`) are in `twologit_core::query` with field docs.
//!   `media_type` is `show` | `movie` | `video` | `music`. Sources:
//!   `windows.media` (Windows media controls) and `windows.media.players`
//!   (local players: command line, MPC-HC web interface).
//!
//!   Reads (reader thread, 10 s timeout):
//!
//!   - `{"type":"media_daily","from_ms":..,"to_ms":..,"subject_id":null,
//!     "media_types":["show","movie"]}` (`subject_id` and `media_types`
//!     optional; empty types = all, at most 4, duplicates ignored) ->
//!     `{"type":"media_daily","from_ms":..,
//!     "to_ms":..,"rows":[MediaDayRow{local_date,media_type,subject_id,
//!     subject_kind,name,total_ms,session_count,item_count,sources,apps}],
//!     "truncated":false}`: one row per show / movie / video / artist per
//!     local day (episodes grouped by show, tracks by artist), union of the
//!     playing time across sources; newest day first. At most 400 days
//!     (`bad_request`).
//!   - `{"type":"media_sessions","subject_id":7,"from_ms":..,"to_ms":..,
//!     "limit":100,"offset":0}` -> `{"type":"media_sessions",
//!     ...Page<MediaSessionRecord>}`: the playback spans of a group (all its
//!     items) or of one item, newest first (item name and kind, season /
//!     episode / year / track number, app, source, start/end, duration_ms,
//!     open, confidence, end_reason). At most 400 days.
//!
//!   Settings / status (engine):
//!
//!   - `{"type":"get_media_settings"}` and `{"type":"set_media_settings",
//!     "media_controls":true,"local_players":true,"mpc_web":false,
//!     "mpc_web_port":13579}` (all four fields) -> `{"type":"media_settings",
//!     ...MediaSettings}`. Written to `config.toml` and applied live;
//!     `bad_request` for a port outside 1024..=65535.
//!   - `{"type":"media_status"}` -> `{"type":"media_status",
//!     ...MediaStatus}`: provider running, media controls active (or the
//!     error), sessions / player processes seen, MPC web reachability and
//!     what plays now (`now_playing`: detection, app, media_type, name,
//!     playing, counted, played_ms).
//! * 6: media servers (Feature 7b, ADR 0006). Records (`MediaServerKind`,
//!   `MediaServerRecord`, `ServerConnection`, `HistoryAvailability`,
//!   `MediaServerSyncCounts`, `MediaServerTest`, `PlexPin`,
//!   `PlexPinState`, `PlexPinStatus`, `StremioSettings`,
//!   `StremioStatus`) are in `twologit_core::query` with field docs.
//!   Changed records: `MediaDayRow` gained `services` (`windows` |
//!   `jellyfin` | `plex` | `stremio`) and `devices`;
//!   `MediaSessionRecord` gained `service` and `device`;
//!   `MediaNowPlaying` gained `device` (detection can now also be
//!   `jellyfin` / `plex` / `stremio`). New sources: `jellyfin.<id>` /
//!   `plex.<id>` (live), `jellyfin.<id>.history` / `plex.<id>.history`
//!   (imported), `stremio`. No response ever contains a token or password.
//!   All are engine commands (30 s timeout for network requests; errors:
//!   `not_found` unknown server, `bad_request` invalid input / address
//!   not allowed / credentials refused, `conflict` (another account on
//!   that server, too many servers), `unavailable` (server unreachable),
//!   `internal`).
//!
//!   - `{"type":"list_media_servers"}` -> `{"type":"media_servers",
//!     "items":[MediaServerRecord...]}`.
//!   - `{"type":"add_media_server","kind":"jellyfin"|"plex",
//!     "base_url":"192.168.1.5:8096","display_name":"Living room"}`
//!     (name optional) -> `{"type":"media_server", ...MediaServerRecord}`.
//!     The address is checked (`https` anywhere, `http` only on this PC /
//!     the local network) and normalised; nothing is contacted.
//!   - `{"type":"remove_media_server","server_id":1}` -> `media_servers`
//!     (the remaining list). Recorded playback stays.
//!   - `{"type":"set_media_server_enabled","server_id":1,"enabled":false}`
//!     -> `media_server`.
//!   - `{"type":"test_media_server","server_id":1}` -> `{"type":
//!     "media_server_test","reachable":true,"server_name":..,"version":..,
//!     "tls":false,"error":null}` (unauthenticated identity request).
//!   - `{"type":"jellyfin_sign_in","server_id":1,"username":"me",
//!     "password":"..."}` -> `media_server` (signed in, connecting). The
//!     password is used for this one request and never stored.
//!   - Plex sign-in, driven by the UI: (1) `{"type":"plex_pin_start",
//!     "server_id":2}` -> `{"type":"plex_pin","server_id":2,"pin_id":..,
//!     "code":"ABCD","auth_url":"https://app.plex.tv/auth#?...",
//!     "expires_utc_ms":..}`; (2) the dashboard opens `auth_url` in the
//!     browser (its `plex_pin_start` command does that itself); (3) poll
//!     `{"type":"plex_pin_poll","server_id":2,"pin_id":..}` every 2 s ->
//!     `{"type":"plex_pin_status","state":"waiting"|"granted"|"expired"|
//!     "failed","message":..,"server":MediaServerRecord|null}` until it is
//!     not `waiting`. Fallback: `{"type":"plex_set_token","server_id":2,
//!     "token":"..."}` -> `media_server`.
//!   - `{"type":"media_server_sync_now","server_id":1}` and
//!     `{"type":"media_server_accept_changes","server_id":1}` ->
//!     `media_server` after at most 3 s (`syncing` true if still running).
//!   - `{"type":"media_server_status","server_id":1}` -> `media_server`.
//!   - `{"type":"get_stremio_settings"}` / `{"type":"set_stremio_settings",
//!     "enabled":true,"port":47710,"cinemeta":false}` -> `{"type":
//!     "stremio_settings", ...StremioSettings}` (`[stremio]` in config.toml,
//!     applied live; `bad_request` for a port outside 1024..=65535).
//!   - `{"type":"stremio_status"}` -> `{"type":"stremio_status",
//!     ...StremioStatus}` (listening, addon_url to install in Stremio, error,
//!     event counters).
//! * 7: file imports (Feature 8a, ADR 0007): Spotify streaming history and
//!   YouTube watch history from files the user picked. Records
//!   (`ImportKind`, `ImportHint`, `ImportState`, `ImportCounts`,
//!   `ImportPhase`, `ImportProgress`, `ImportRecord`, `MediaViewsDailyQuery`,
//!   `MediaViewDayRow`, `MediaViewsDaily`) are in `twologit_core::query`.
//!   Changed records: `MediaType` gained `podcast` and `audiobook` (podcast
//!   episodes are grouped by podcast in `media_daily`); `MediaSessionRecord`
//!   gained `album` and `chapter`; `media_types` accepts at most 6 entries.
//!   New sources: `spotify.import` (plays, `media_playback` spans, service
//!   `spotify`) and `youtube.import` (views, service `youtube`). Nothing is
//!   sent anywhere; the file's path and name are never stored, logged or
//!   returned.
//!
//!   Engine commands (10 s timeout; `remove_import` and
//!   `import_accept_changes` 35 s):
//!
//!   - `{"type":"import_file","path":"C:\\...\\my_spotify_data.zip",
//!     "kind":"auto"|"spotify"|"youtube"}` (`kind` optional, default `auto`)
//!     -> `{"type":"import", ...ImportRecord}` with `state: "running"` at
//!     once; the work runs on its own thread (poll `import_status`). The
//!     path must be a regular local `.zip` (any size) or `.json` (<= 1024
//!     MiB) file: `bad_request` otherwise (directory, device, UNC / `\\?\`
//!     path, link, other extension, too large), `not_found` when a ZIP has
//!     no history in it (another part of a split export may). `conflict`
//!     while another import runs. The dashboard's `import_pick_file` command opens the
//!     Windows file dialog and sends this itself; the page never sees the
//!     path.
//!   - `{"type":"import_status","id":3}` -> `import` (with `progress` while
//!     running). `not_found` for an unknown id.
//!   - `{"type":"list_imports"}` -> `{"type":"imports","items":[ImportRecord
//!     ...]}`, newest first (at most 200).
//!   - `{"type":"cancel_import","id":3}` -> `import` (`cancelled` once the
//!     current batch is written; plays written so far stay until removed).
//!     `conflict` if it is not running.
//!   - `{"type":"remove_import","id":3}` -> `imports` (remaining). Deletes
//!     the plays / views that no other import contains (with their
//!     corrections and tags) and shows again what this import had hidden.
//!     Irreversible except by importing the file again: the UI must
//!     confirm. `conflict` while it runs.
//!   - `{"type":"import_accept_changes","id":3}` -> `import`: applies the
//!     hiding the mass-change guard held back (`state: "guard"`).
//!     `conflict` if nothing waits or a newer import of that kind exists.
//!
//!   Reads (reader thread):
//!
//!   - `{"type":"media_views_daily","from_ms":..,"to_ms":..,"subject_id":
//!     null,"media_types":["video"]}` -> `{"type":"media_views_daily",
//!     "from_ms":..,"to_ms":..,"rows":[MediaViewDayRow{local_date,
//!     media_type,subject_id,subject_kind,name,view_count,item_count,
//!     services,channels}],"truncated":false}`: YouTube views per video /
//!     artist per local day. Views have no duration and are in no time
//!     total (`get_totals`, `media_daily`, games). At most 400 days.
//! * 8: live music services (Feature 8b, ADR 0008): Spotify (recently
//!   played, the user's own Spotify app + PKCE sign-in) and Last.fm
//!   (scrobbles, the user's own API key). Records (`MusicServiceKind`,
//!   `MusicServiceState`, `MusicServiceRecord`, `MusicSyncCounts`,
//!   `MusicBackfill`, `MusicNowPlaying`, `SpotifySignIn`,
//!   `SpotifySignInState`, `SpotifySignInStatus`, `MusicServiceTest`) are in
//!   `twologit_core::query`. Changed records: `ImportCounts` gained
//!   `replaced_lastfm`; `media_status.now_playing` may contain the track
//!   Last.fm reports as playing (`detection: "lastfm"`, `device:
//!   "Last.fm"`; not stored until it is a dated scrobble). New sources:
//!   `spotify.live.<id>` (service `spotify`) and `lastfm.<id>` (service
//!   `lastfm`): `media_playback` spans tracked `imported_estimated`. No
//!   answer ever contains a token or an API key. Engine commands (10 s
//!   timeout; `test_music_service` and `music_service_sync_now` 35 s; errors:
//!   `not_found` unknown account, `bad_request` invalid input, `conflict`
//!   too many accounts / profile already connected / another Spotify
//!   account / not signed in, `unavailable` service unreachable):
//!
//!   - `{"type":"list_music_services"}` -> `{"type":"music_services",
//!     "items":[MusicServiceRecord...]}`.
//!   - `{"type":"add_music_service","kind":"spotify","client_id":"<32 hex>",
//!     "display_name":"My Spotify"}` or `{"type":"add_music_service",
//!     "kind":"lastfm","username":"me","api_key":"<32 hex>"}` (name optional)
//!     -> `{"type":"music_service", ...MusicServiceRecord}`. Nothing is
//!     contacted. A Last.fm account starts syncing at once (backfill of the
//!     whole history, then every 30 min); a Spotify one after its sign-in.
//!   - `{"type":"remove_music_service","service_id":1}` -> `music_services`
//!     (the remaining list). Its plays stay; its secret is deleted.
//!   - `{"type":"set_music_service_enabled","service_id":1,"enabled":false}`
//!     -> `music_service`.
//!   - `{"type":"configure_music_service","service_id":1,"display_name":..,
//!     "client_id":..,"api_key":..}` (each optional) -> `music_service`. A
//!     new Spotify Client ID signs the account out.
//!   - Spotify sign-in, driven by the UI: (1) `{"type":
//!     "spotify_sign_in_start","service_id":1}` -> `{"type":"spotify_sign_in",
//!     "service_id":1,"sign_in_id":..,"auth_url":"https://accounts.spotify.com/
//!     authorize?...","redirect_uri":"http://127.0.0.1:<port>/2logit/spotify/
//!     callback","expires_utc_ms":..}` (the engine listens once on that port,
//!     127.0.0.1 only, for 5 min); (2) the dashboard opens `auth_url` (its
//!     `spotify_sign_in_start` command does that itself); (3) poll
//!     `{"type":"spotify_sign_in_poll","service_id":1,"sign_in_id":..}` every
//!     1-2 s -> `{"type":"spotify_sign_in_status","state":"waiting"|
//!     "granted"|"denied"|"expired"|"failed","message":..,"service":
//!     MusicServiceRecord|null}` until it is not `waiting`.
//!   - `{"type":"test_music_service","service_id":1}` -> `{"type":
//!     "music_service_test","ok":true,"account_name":..,"error":null}`.
//!   - `{"type":"music_service_sync_now","service_id":1}` -> `music_service`
//!     after at most 3 s (`syncing` true while it runs; at most once per 5 s).
//!   - `{"type":"music_service_status","service_id":1}` -> `music_service`.
//! * 10: song covers from Windows' media controls (ADR 0005). Records
//!   (`SongCoversQuery`, `SongCovers`, `SongCoverEntry`, `SongCover`,
//!   `SongCoverSource`) are in `twologit_core::query`. Changed record:
//!   `MediaSettings` gained `song_covers` (always in answers; optional in
//!   `set_media_settings`, where an absent field keeps the current value,
//!   so a page that predates it never switches covers off). Switching it off
//!   deletes every kept cover. Read (reader thread, 10 s timeout):
//!
//!   - `{"type":"get_song_covers","subject_ids":[12,15]}` (1..=8 positive
//!     `music_track` ids, duplicates ignored; `bad_request` otherwise) ->
//!     `{"type":"song_covers","items":[{"subject_id":12,"cover":{"mime":
//!     "image/jpeg","data_uri":"data:image/jpeg;base64,...","source":
//!     "windows"|"spotify","exportable":true,"album":"Hits"|null}},
//!     {"subject_id":15,"cover":null}],"deferred":[]}`. `album` is the
//!     album (as the app reported it) the track was playing under when the
//!     cover was captured: use a cover for an album only if the names
//!     match (a track keeps its first cover even if later played under
//!     another album). `cover` is `null` when the track has none,
//!     is not a track, or it, its artist or the app it came from is
//!     excluded. A cover is at most 512 KiB (PNG / JPEG / WebP by magic
//!     bytes); the data URIs of one answer stay below 900 KiB, so covers that
//!     did not fit are listed in `deferred` (ask again; the first one always
//!     fits). `source: "spotify"` covers live only in engine memory (at most
//!     24 and 4 MiB, 24 h, gone when the engine stops) and have
//!     `exportable: false`: show them, never export or save them.
//! * 11: the user's own changes to the history (Features 4 and 11). `SpanQuery`
//!   gained `search`, `shown_only` and `active_only`. One engine command,
//!   `{"type":"edit_history","action":..}` with the actions of
//!   `HistoryEdit`: `set_times`, `restore_times` and `set_hidden` (one
//!   finished entry), `rename` and `set_category` (one item),
//!   `save_category` and `delete_category`, `add_entry`, `start_timer` and
//!   `stop_timer` (own activities: `custom` spans of source `manual`).
//!   Answer: `span`, `subject` or `categories`, after the change. Errors:
//!   `not_found`, `bad_request` (times, names) and `conflict` (entry still
//!   running, timer already running, category name taken or built in).
//! * 12: website tracking (Feature 5). `report_site` is what the browser
//!   helper sends: the browser's executable name, the helper's process id and
//!   the host name in front (or null); answer `site_reported` with
//!   `recording` (false: tracking is off, the helper ends). `get_web_settings`
//!   / `set_web_settings` (`[web]`, inline fields; `bad_request` for a
//!   `never` entry that is not a site name) and `web_status`.
//! * 13: merged entries (ADR 0011) and the media library. `edit_history`
//!   gained `merge` (`subject_id`, `into_subject_id`; answer: the target
//!   `subject`) and `separate` (`subject_id`; answer: that `subject`):
//!   `bad_request` for the same item, kinds that do not merge (see
//!   `mergeable_kinds`), a target that is itself merged, or a game still
//!   waiting for an answer; `conflict` when already merged / not merged.
//!   `SubjectRecord` gained `merged_into_subject_id` and `merged_count`;
//!   `SubjectQuery` gained `merged_into` (lists the entries merged into
//!   that subject); without it merged entries are no longer listed. Every
//!   total, daily view, game and media figure counts a merged entry under
//!   its target; `SpanRecord::effective_subject_id` is the target. Read
//!   (reader thread): `{"type":"list_media", ..}` with the inline fields of
//!   `MediaLibraryQuery` -> `{"type":"media_library","items":[..],"total":..,
//!   "limit":..,"offset":..}` (`MediaLibraryRow`).
//! * 14: `{"type":"set_pause","minutes":60}` pauses tracking on this PC for
//!   that long from now (1 to [`MAX_PAUSE_MINUTES`]; otherwise
//!   `bad_request`), `"minutes":null` ends the pause. Answer: `status`.
//!   `EngineStatus` gained `paused_until_ms`; `SpanQuery` gained
//!   `skip_short`.
//! * 15: "Clean up old entries" (records `CleanupCounts`, `CleanupPreview`,
//!   `CleanupResult` in `twologit_core::query`). Both are slow database work
//!   (35 s timeout).
//!   - `{"type":"cleanup_preview"}` (reader thread) -> `{"type":
//!     "cleanup_preview","entries":{"app_foreground":..,"web_active":..,
//!     "app_running":..,"total":..},"db_file_bytes":..}`: what a clean-up
//!     would delete now.
//!   - `{"type":"cleanup_run"}` (engine) -> `{"type":"cleanup_done",
//!     "deleted":{..same counts..},"backup_path":"C:\\...\\2logit.db.
//!     before-cleanup-20261228-153045"|null}`. Copies the database next to
//!     it first and deletes nothing if that fails (`internal`); deletes in
//!     batches, tracking goes on in between; `backup_path` is null when
//!     nothing was found. `conflict` while a clean-up runs. A run that
//!     outlasts the timeout finishes anyway (ask for a preview again).
//! * 16: statuses, ratings, books and next episodes (ADR 0012; records
//!   `MarkStatus`, `Mark`, `Book`, `BookInput`, `BookQuery`, `BookSort`,
//!   `NextEpisodesQuery`, `NextEpisodes`, `NextEpisode` in
//!   `twologit_core::query`). Only what the user chose is shown.
//!   - `{"type":"set_mark","subject_id":12,"status":"finished"|null,
//!     "rating":9|null}` (engine) -> `{"type":"mark","subject_id":12,
//!     "status":..,"rating":..,"updated_utc_ms":..}`: replaces both values
//!     of a movie, show or game (`status` one of `planned`, `in_progress`,
//!     `finished`, `on_hold`, `dropped`; `rating` 1 to 10). A merged entry's
//!     mark is written to the entry it is merged into, which `subject_id`
//!     in the answer names. `not_found`; `bad_request` for other kinds or
//!     values.
//!   - `MediaLibraryRow` (`list_media`) and `GameSummary` (`list_games`)
//!     gained `status` and `rating` (null for other kinds);
//!     `MediaLibraryQuery` and `GameQuery` gained `status` (a filter; `total`
//!     counts the matches).
//!   - Books (entered by the user; no time): `{"type":"list_books",
//!     "status":null,"search":null,"sort":"updated"|"title"|"author"|
//!     "rating","limit":50,"offset":0}` (reader) -> `{"type":"books",
//!     ...Page<Book>}`; `{"type":"get_book","id":3}` (reader) ->
//!     `{"type":"book", ...Book}` or `not_found`; `{"type":"save_book",
//!     "id":null|3,"book":{...BookInput}}` (engine) adds or replaces ->
//!     `book` (`bad_request` for invalid fields or past 20,000 books,
//!     `not_found`); `{"type":"delete_book","id":3}` (engine) ->
//!     `{"type":"book_deleted","id":3}` or `not_found`.
//!   - `{"type":"list_next_episodes","from_ms":..,"to_ms":..,"first_per_show":false,"limit":50}`
//!     (reader) -> `{"type":"next_episodes","items":[{"imdb_id",
//!     "show_name","show_subject_id","season","episode","title",
//!     "released_utc_ms"}],"show_count":..,"received_utc_ms":..,
//!     "fetched_utc_ms":..}`: episodes of the shows of the user's Stremio
//!     calendar, oldest first; at most 400 days (`bad_request`).
//!   - `StremioSettings` gained `calendar` (missing = false);
//!     `StremioStatus` gained `calendar`, `calendar_received_utc_ms`,
//!     `calendar_shows` and `manifest_read_utc_ms`.
//! * 17: finished movies for a Letterboxd file (ADR 0014; records
//!   `LetterboxdQuery`, `LetterboxdMovie`).
//!   - `{"type":"list_letterboxd","sent":false,"limit":50,"offset":0}`
//!     (reader) -> `{"type":"letterboxd", ...Page<LetterboxdMovie>}`, last
//!     watched first; at most 200 per page.
//!   - `{"type":"set_letterboxd_sent","subject_ids":[12],"sent":true}`
//!     (engine; 1 to 500 movies, all or nothing) ->
//!     `{"type":"letterboxd_sent","count":1}`; `not_found`; `bad_request`
//!     for other kinds.
//!   - `{"type":"read_letterboxd_file","path":"C:\\...\\letterboxd.zip",
//!     "offset":0}` (engine) -> `{"type":"letterboxd_file",
//!     ...Page<LetterboxdFileMovie>}`: the movies of a Letterboxd export (the
//!     ZIP or one of its CSV files), 200 per page. Nothing is written. Path
//!     rules and redaction as `import_file`.
//!   - `{"type":"import_letterboxd","movies":[LetterboxdFileMovie]}` (1 to
//!     200, all or nothing) -> `{"type":"letterboxd_imported","added":1,
//!     "updated":0,"unchanged":0}`.
//! * 18: lists from IMDb, TV Time, MyAnimeList and Goodreads (ADR 0015).
//!   - `{"type":"read_list_file","source":"imdb","path":"C:\\...\\x.csv",
//!     "offset":0}` (engine) -> `{"type":"list_file", ...ListFile}`, 200 per
//!     page. Nothing is written. Path rules and redaction as `import_file`.
//!   - `{"type":"import_list","source":"imdb","path":"...","keys":["tt1"]}`
//!     (1 to 200 keys of the file, all or nothing; the file is read again)
//!     -> `{"type":"list_imported","added":1,"updated":0,"unchanged":0}`.
//!   - `{"type":"get_imported_title","subject_id":12}` (reader) ->
//!     `{"type":"imported_title", ...ImportedTitle}`: episodes watched
//!     according to imported lists.

use serde::{Deserialize, Serialize};
use twologit_core::GameSource;
use twologit_core::query::{ActivityDailyQuery, ReportTotals};
use twologit_core::query::{Book, BookInput, BookQuery, Mark, MarkStatus};
use twologit_core::query::{
    CandidateAnswer, CategoryRecord, DbInfo, DeviceRecord, GameCandidateRecord, GameLobbyStatus,
    GameQuery, GameSummary, GamesDaily, GamesDailyQuery, GamesSettings, ImportHint, ImportRecord,
    MediaDaily, MediaDailyQuery, MediaLibraryQuery, MediaLibraryRow, MediaServerKind,
    MediaServerRecord, MediaServerTest, MediaSessionRecord, MediaSessionsQuery, MediaSettings,
    MediaStatus, MediaViewsDaily, MediaViewsDailyQuery, Page, PlexPin, PlexPinStatus, Settings,
    SourceRecord, SpanDetail, SpanQuery, SpanRecord, StremioSettings, StremioStatus, SubjectQuery,
    SubjectRecord, Totals, TotalsQuery,
};
use twologit_core::query::{CleanupPreview, CleanupResult};
use twologit_core::query::{HistoryEdit, SongCovers, SongCoversQuery};
use twologit_core::query::{
    ImportedTitle, LetterboxdFileMovie, LetterboxdImported, LetterboxdMovie, LetterboxdQuery,
    ListFile, ListSource,
};
use twologit_core::query::{
    MusicServiceKind, MusicServiceRecord, MusicServiceTest, SpotifySignIn, SpotifySignInStatus,
};
use twologit_core::query::{NextEpisodes, NextEpisodesQuery};
use twologit_core::query::{TraktSignIn, TraktSignInStatus, TraktStatus};
use twologit_core::query::{WebSettings, WebStatus};
use twologit_core::secret::SecretString;

/// Bump on any incompatible change to the messages below or to the records
/// in `twologit_core::query`.
pub const PROTOCOL_VERSION: u32 = 18;

/// Longest pause of tracking (`set_pause`).
pub const MAX_PAUSE_MINUTES: u32 = 24 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Must be the first message on a connection.
    Hello {
        protocol_version: u32,
        client: String,
    },
    Ping,
    GetStatus,
    /// Ask the engine to shut down cleanly.
    Shutdown,

    // ---- read-only data inspection (protocol 2) ----
    /// -> [`Response::DbInfo`]
    GetDbInfo,
    /// -> [`Response::Devices`]
    ListDevices,
    /// -> [`Response::Sources`]
    ListSources,
    /// -> [`Response::Categories`]
    ListCategories,
    /// -> [`Response::Subjects`]. Fields of [`SubjectQuery`] are inline.
    ListSubjects(SubjectQuery),
    /// -> [`Response::Spans`]. Fields of [`SpanQuery`] are inline.
    ListSpans(SpanQuery),
    /// -> [`Response::Span`], or an error with [`ErrorCode::NotFound`].
    GetSpan {
        id: i64,
    },
    /// -> [`Response::Totals`]. Fields of [`TotalsQuery`] are inline.
    GetTotals(TotalsQuery),
    ReportTotals(TotalsQuery),
    ActivityDaily(ActivityDailyQuery),

    // ---- writes and settings (protocol 3) ----
    /// Exclude a subject from tracking and totals (or include it again).
    /// -> [`Response::Subject`], or [`ErrorCode::NotFound`].
    SetSubjectExcluded {
        subject_id: i64,
        excluded: bool,
    },
    /// A user edit (protocol 11). -> [`Response::Span`],
    /// [`Response::Subject`] or [`Response::Categories`].
    EditHistory(HistoryEdit),
    /// -> [`Response::Settings`]
    GetSettings,
    /// Change the idle threshold (seconds). -> [`Response::Settings`], or
    /// [`ErrorCode::BadRequest`] if out of range.
    SetSettings {
        idle_threshold_secs: u32,
    },

    // ---- games (protocol 4) ----
    /// -> [`Response::GameCandidates`]
    ListGameCandidates,
    /// -> [`Response::GameCandidate`]
    AnswerGameCandidate {
        candidate_id: i64,
        answer: CandidateAnswer,
    },
    /// -> [`Response::Subject`] (the game).
    MarkAsGame {
        subject_id: i64,
        #[serde(default)]
        name: Option<String>,
    },
    /// -> [`Response::Subject`] (the subject given).
    UnmarkGame {
        subject_id: i64,
    },
    /// -> [`Response::Games`]. Fields of [`GameQuery`] are inline.
    ListGames(GameQuery),
    /// -> [`Response::GamesDaily`]. Fields of [`GamesDailyQuery`] are inline.
    GamesDaily(GamesDailyQuery),
    /// -> [`Response::GamesSettings`]
    GetGamesSettings,
    /// -> [`Response::GamesSettings`]
    SetGamesSettings {
        source: GameSource,
    },
    /// -> [`Response::GameLobbyStatus`]
    GamelobbyStatus,
    /// -> [`Response::GameLobbyStatus`]
    GamelobbySyncNow,
    /// -> [`Response::GameLobbyStatus`]
    GamelobbyAcceptChanges,
    /// Local GameLobbies cover filenames for an imported game.
    GamelobbyCoverFiles {
        key: String,
    },

    // ---- media (protocol 5) ----
    /// -> [`Response::MediaDaily`]. Fields of [`MediaDailyQuery`] are inline.
    MediaDaily(MediaDailyQuery),
    /// -> [`Response::MediaSessions`]. Fields of [`MediaSessionsQuery`] are inline.
    MediaSessions(MediaSessionsQuery),
    /// -> [`Response::MediaSettings`]
    GetMediaSettings,
    /// -> [`Response::MediaSettings`]. Fields of [`MediaSettings`] are inline.
    SetMediaSettings(MediaSettings),
    /// -> [`Response::MediaStatus`]
    MediaStatus,

    // ---- media servers (protocol 6) ----
    /// -> [`Response::MediaServers`]
    ListMediaServers,
    /// -> [`Response::MediaServer`]
    AddMediaServer {
        kind: MediaServerKind,
        base_url: String,
        #[serde(default)]
        display_name: Option<String>,
    },
    /// -> [`Response::MediaServers`]
    RemoveMediaServer {
        server_id: i64,
    },
    /// -> [`Response::MediaServer`]
    SetMediaServerEnabled {
        server_id: i64,
        enabled: bool,
    },
    /// -> [`Response::MediaServerTest`]
    TestMediaServer {
        server_id: i64,
    },
    /// -> [`Response::MediaServer`]
    JellyfinSignIn {
        server_id: i64,
        username: String,
        password: SecretString,
    },
    /// -> [`Response::PlexPin`]
    PlexPinStart {
        server_id: i64,
    },
    /// -> [`Response::PlexPinStatus`]
    PlexPinPoll {
        server_id: i64,
        pin_id: i64,
    },
    /// -> [`Response::MediaServer`]
    PlexSetToken {
        server_id: i64,
        token: SecretString,
    },
    /// -> [`Response::MediaServer`]
    MediaServerSyncNow {
        server_id: i64,
    },
    /// -> [`Response::MediaServer`]
    MediaServerAcceptChanges {
        server_id: i64,
    },
    /// -> [`Response::MediaServer`]
    MediaServerStatus {
        server_id: i64,
    },
    /// -> [`Response::StremioSettings`]
    GetStremioSettings,
    /// -> [`Response::StremioSettings`]. Fields of [`StremioSettings`] are inline.
    SetStremioSettings(StremioSettings),
    /// -> [`Response::StremioStatus`]
    StremioStatus,

    // ---- website tracking (protocol 12) ----
    /// -> [`Response::WebSettings`]
    GetWebSettings,
    /// -> [`Response::WebSettings`]
    SetWebSettings(WebSettings),
    /// -> [`Response::WebStatus`]
    WebStatus,
    /// Pause tracking, or (`None`) end the pause. -> [`Response::Status`]
    SetPause {
        minutes: Option<u32>,
    },
    /// From the browser helper. -> [`Response::SiteReported`]
    ReportSite {
        /// Executable name of the browser (`firefox.exe`).
        browser: String,
        /// Process id of the helper (one per browser profile).
        helper: u32,
        /// Host name in front, never an address; null: none.
        host: Option<String>,
    },

    // ---- file imports (protocol 7) ----
    /// -> [`Response::Import`]. The path is redacted in `Debug` and never
    /// stored or logged.
    ImportFile {
        path: SecretString,
        #[serde(default)]
        kind: ImportHint,
    },
    /// -> [`Response::Import`]
    ImportStatus {
        id: i64,
    },
    /// -> [`Response::Imports`]
    ListImports,
    /// -> [`Response::Import`]
    CancelImport {
        id: i64,
    },
    /// -> [`Response::Imports`] (the remaining list)
    RemoveImport {
        id: i64,
    },
    /// -> [`Response::Import`]
    ImportAcceptChanges {
        id: i64,
    },
    /// -> [`Response::MediaViewsDaily`]. Fields of [`MediaViewsDailyQuery`] are inline.
    MediaViewsDaily(MediaViewsDailyQuery),
    /// -> [`Response::MediaLibrary`] (protocol 13). Fields of
    /// [`MediaLibraryQuery`] are inline.
    ListMedia(MediaLibraryQuery),

    // ---- music services (protocol 8) ----
    /// -> [`Response::MusicServices`]
    ListMusicServices,
    /// -> [`Response::MusicService`]
    AddMusicService {
        kind: MusicServiceKind,
        #[serde(default)]
        display_name: Option<String>,
        /// Spotify: the Client ID of the user's Spotify app.
        #[serde(default)]
        client_id: Option<String>,
        /// Last.fm: the profile name.
        #[serde(default)]
        username: Option<String>,
        /// Last.fm: the user's API key (stored encrypted, never returned).
        #[serde(default)]
        api_key: Option<SecretString>,
    },
    /// -> [`Response::MusicServices`]
    RemoveMusicService {
        service_id: i64,
    },
    /// -> [`Response::MusicService`]
    SetMusicServiceEnabled {
        service_id: i64,
        enabled: bool,
    },
    /// -> [`Response::MusicService`]
    ConfigureMusicService {
        service_id: i64,
        #[serde(default)]
        display_name: Option<String>,
        #[serde(default)]
        client_id: Option<String>,
        #[serde(default)]
        api_key: Option<SecretString>,
    },
    /// -> [`Response::SpotifySignIn`]
    SpotifySignInStart {
        service_id: i64,
    },
    /// -> [`Response::SpotifySignInStatus`]
    SpotifySignInPoll {
        service_id: i64,
        sign_in_id: i64,
    },
    /// -> [`Response::MusicServiceTest`]
    TestMusicService {
        service_id: i64,
    },
    /// -> [`Response::MusicService`]
    MusicServiceSyncNow {
        service_id: i64,
    },
    /// -> [`Response::MusicService`]
    MusicServiceStatus {
        service_id: i64,
    },
    TraktStatus,
    TraktSignInStart {
        client_id: String,
    },
    TraktSignInPoll {
        sign_in_id: i64,
    },
    TraktSyncNow,
    TraktDisconnect,

    // ---- song covers (protocol 10) ----
    /// -> [`Response::SongCovers`]. Fields of [`SongCoversQuery`] are inline.
    GetSongCovers(SongCoversQuery),

    // ---- clean-up (protocol 15) ----
    /// -> [`Response::CleanupPreview`]
    CleanupPreview,
    /// -> [`Response::CleanupDone`]
    CleanupRun,

    // ---- statuses, books, next episodes (protocol 16) ----
    /// Replace the status and rating of a movie, show or game.
    /// -> [`Response::Mark`]
    SetMark {
        subject_id: i64,
        #[serde(default)]
        status: Option<MarkStatus>,
        #[serde(default)]
        rating: Option<u8>,
    },
    /// -> [`Response::Books`]. Fields of [`BookQuery`] are inline.
    ListBooks(BookQuery),
    /// -> [`Response::Book`]
    GetBook {
        id: i64,
    },
    /// Add (`id: None`) or replace a book. -> [`Response::Book`]
    SaveBook {
        #[serde(default)]
        id: Option<i64>,
        book: BookInput,
    },
    /// -> [`Response::BookDeleted`]
    DeleteBook {
        id: i64,
    },
    /// -> [`Response::NextEpisodes`]. Fields of [`NextEpisodesQuery`] are inline.
    ListNextEpisodes(NextEpisodesQuery),

    // ---- Letterboxd file (protocol 17) ----
    /// -> [`Response::Letterboxd`]. Fields of [`LetterboxdQuery`] are inline.
    ListLetterboxd(LetterboxdQuery),
    /// -> [`Response::LetterboxdSent`]
    SetLetterboxdSent {
        subject_ids: Vec<i64>,
        sent: bool,
    },
    /// -> [`Response::LetterboxdFile`]. The path is redacted in `Debug` and
    /// never stored or logged.
    ReadLetterboxdFile {
        path: SecretString,
        #[serde(default)]
        offset: u64,
    },
    /// -> [`Response::LetterboxdImported`]
    ImportLetterboxd {
        movies: Vec<LetterboxdFileMovie>,
    },

    // ---- Lists from other sites (protocol 18) ----
    /// -> [`Response::ListFile`]. The path is redacted in `Debug` and never
    /// stored or logged.
    ReadListFile {
        source: ListSource,
        path: SecretString,
        #[serde(default)]
        offset: u64,
    },
    /// -> [`Response::ListImported`]
    ImportList {
        source: ListSource,
        path: SecretString,
        keys: Vec<String>,
    },
    /// -> [`Response::ImportedTitle`]
    GetImportedTitle {
        subject_id: i64,
    },
}

impl Request {
    /// Requests that contact a media server or plex.tv (protocol 6): they
    /// get [`NETWORK_REQUEST_TIMEOUT`] instead of the usual 10 s.
    pub fn is_network(&self) -> bool {
        matches!(
            self,
            Request::TestMediaServer { .. }
                | Request::JellyfinSignIn { .. }
                | Request::PlexPinStart { .. }
                | Request::PlexPinPoll { .. }
                | Request::PlexSetToken { .. }
                | Request::MediaServerSyncNow { .. }
                | Request::MediaServerAcceptChanges { .. }
                // Slow database work (protocol 7): removing or accepting an
                // import of a few hundred thousand plays.
                | Request::RemoveImport { .. }
                | Request::ImportAcceptChanges { .. }
                // Music services (protocol 8).
                | Request::TestMusicService { .. }
                | Request::MusicServiceSyncNow { .. }
                // Clean-up (protocol 15): a pass over every span.
                | Request::CleanupPreview
                | Request::CleanupRun
                // Unpacks and reads the whole file (protocol 17).
                | Request::ReadLetterboxdFile { .. }
                | Request::ReadListFile { .. }
                | Request::ImportList { .. }
        )
    }
}

/// The music-service requests (protocol 8), as handed to the engine's music
/// service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MusicServiceCommand {
    List,
    Add {
        kind: MusicServiceKind,
        display_name: Option<String>,
        client_id: Option<String>,
        username: Option<String>,
        api_key: Option<SecretString>,
    },
    Remove {
        service_id: i64,
    },
    SetEnabled {
        service_id: i64,
        enabled: bool,
    },
    Configure {
        service_id: i64,
        display_name: Option<String>,
        client_id: Option<String>,
        api_key: Option<SecretString>,
    },
    SignInStart {
        service_id: i64,
    },
    SignInPoll {
        service_id: i64,
        sign_in_id: i64,
    },
    Test {
        service_id: i64,
    },
    SyncNow {
        service_id: i64,
    },
    Status {
        service_id: i64,
    },
}

/// Timeout of [`Request::is_network`] requests (server and client side).
pub const NETWORK_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(35);

/// The media-server requests (protocol 6), as handed to the engine's media
/// server service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaServerCommand {
    List,
    Add {
        kind: MediaServerKind,
        base_url: String,
        display_name: Option<String>,
    },
    Remove {
        server_id: i64,
    },
    SetEnabled {
        server_id: i64,
        enabled: bool,
    },
    Test {
        server_id: i64,
    },
    JellyfinSignIn {
        server_id: i64,
        username: String,
        password: SecretString,
    },
    PlexPinStart {
        server_id: i64,
    },
    PlexPinPoll {
        server_id: i64,
        pin_id: i64,
    },
    PlexSetToken {
        server_id: i64,
        token: SecretString,
    },
    SyncNow {
        server_id: i64,
    },
    AcceptChanges {
        server_id: i64,
    },
    Status {
        server_id: i64,
    },
    StremioStatus,
    TraktStatus,
    TraktSignInStart {
        client_id: String,
    },
    TraktSignInPoll {
        sign_in_id: i64,
    },
    TraktSyncNow,
    TraktDisconnect,
}

/// The file-import requests (protocol 7), as handed to the engine's import
/// service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportCommand {
    Start {
        path: SecretString,
        kind: ImportHint,
    },
    Status {
        id: i64,
    },
    List,
    Cancel {
        id: i64,
    },
    Remove {
        id: i64,
    },
    AcceptChanges {
        id: i64,
    },
}

/// The write / settings requests, as handed to [`crate::EngineApi::command`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    SetSubjectExcluded {
        subject_id: i64,
        excluded: bool,
    },
    EditHistory(HistoryEdit),
    GetSettings,
    SetSettings {
        idle_threshold_secs: u32,
    },
    AnswerGameCandidate {
        candidate_id: i64,
        answer: CandidateAnswer,
    },
    MarkAsGame {
        subject_id: i64,
        name: Option<String>,
    },
    UnmarkGame {
        subject_id: i64,
    },
    GetGamesSettings,
    SetGamesSettings {
        source: GameSource,
    },
    GamelobbyStatus,
    GamelobbySyncNow,
    GamelobbyAcceptChanges,
    GamelobbyCoverFiles {
        key: String,
    },
    GetMediaSettings,
    SetMediaSettings(MediaSettings),
    MediaStatus,
    MediaServer(MediaServerCommand),
    GetStremioSettings,
    SetStremioSettings(StremioSettings),
    GetWebSettings,
    SetWebSettings(WebSettings),
    WebStatus,
    SetPause {
        minutes: Option<u32>,
    },
    ReportSite {
        browser: String,
        helper: u32,
        host: Option<String>,
    },
    Import(ImportCommand),
    Music(MusicServiceCommand),
    /// Delete the entries `cleanup_preview` counts (protocol 15).
    CleanupRun,
    /// Protocol 16.
    SetMark {
        subject_id: i64,
        status: Option<MarkStatus>,
        rating: Option<u8>,
    },
    SaveBook {
        id: Option<i64>,
        book: BookInput,
    },
    DeleteBook {
        id: i64,
    },
    /// Protocol 17.
    SetLetterboxdSent {
        subject_ids: Vec<i64>,
        sent: bool,
    },
    ReadLetterboxdFile {
        path: SecretString,
        offset: u64,
    },
    ImportLetterboxd {
        movies: Vec<LetterboxdFileMovie>,
    },
    /// Protocol 18.
    ReadListFile {
        source: ListSource,
        path: SecretString,
        offset: u64,
    },
    ImportList {
        source: ListSource,
        path: SecretString,
        keys: Vec<String>,
    },
}

impl Command {
    /// The command a request asks for, or `None` for the other requests.
    pub fn from_request(request: &Request) -> Option<Command> {
        Some(match request {
            Request::SetSubjectExcluded {
                subject_id,
                excluded,
            } => Command::SetSubjectExcluded {
                subject_id: *subject_id,
                excluded: *excluded,
            },
            Request::EditHistory(edit) => Command::EditHistory(edit.clone()),
            Request::GetSettings => Command::GetSettings,
            Request::SetSettings {
                idle_threshold_secs,
            } => Command::SetSettings {
                idle_threshold_secs: *idle_threshold_secs,
            },
            Request::AnswerGameCandidate {
                candidate_id,
                answer,
            } => Command::AnswerGameCandidate {
                candidate_id: *candidate_id,
                answer: answer.clone(),
            },
            Request::MarkAsGame { subject_id, name } => Command::MarkAsGame {
                subject_id: *subject_id,
                name: name.clone(),
            },
            Request::UnmarkGame { subject_id } => Command::UnmarkGame {
                subject_id: *subject_id,
            },
            Request::GetGamesSettings => Command::GetGamesSettings,
            Request::SetGamesSettings { source } => Command::SetGamesSettings { source: *source },
            Request::GamelobbyStatus => Command::GamelobbyStatus,
            Request::GamelobbySyncNow => Command::GamelobbySyncNow,
            Request::GamelobbyAcceptChanges => Command::GamelobbyAcceptChanges,
            Request::GamelobbyCoverFiles { key } => {
                Command::GamelobbyCoverFiles { key: key.clone() }
            }
            Request::GetMediaSettings => Command::GetMediaSettings,
            Request::SetMediaSettings(s) => Command::SetMediaSettings(s.clone()),
            Request::MediaStatus => Command::MediaStatus,
            Request::ListMediaServers => Command::MediaServer(MediaServerCommand::List),
            Request::AddMediaServer {
                kind,
                base_url,
                display_name,
            } => Command::MediaServer(MediaServerCommand::Add {
                kind: *kind,
                base_url: base_url.clone(),
                display_name: display_name.clone(),
            }),
            Request::RemoveMediaServer { server_id } => {
                Command::MediaServer(MediaServerCommand::Remove {
                    server_id: *server_id,
                })
            }
            Request::SetMediaServerEnabled { server_id, enabled } => {
                Command::MediaServer(MediaServerCommand::SetEnabled {
                    server_id: *server_id,
                    enabled: *enabled,
                })
            }
            Request::TestMediaServer { server_id } => {
                Command::MediaServer(MediaServerCommand::Test {
                    server_id: *server_id,
                })
            }
            Request::JellyfinSignIn {
                server_id,
                username,
                password,
            } => Command::MediaServer(MediaServerCommand::JellyfinSignIn {
                server_id: *server_id,
                username: username.clone(),
                password: password.clone(),
            }),
            Request::PlexPinStart { server_id } => {
                Command::MediaServer(MediaServerCommand::PlexPinStart {
                    server_id: *server_id,
                })
            }
            Request::PlexPinPoll { server_id, pin_id } => {
                Command::MediaServer(MediaServerCommand::PlexPinPoll {
                    server_id: *server_id,
                    pin_id: *pin_id,
                })
            }
            Request::PlexSetToken { server_id, token } => {
                Command::MediaServer(MediaServerCommand::PlexSetToken {
                    server_id: *server_id,
                    token: token.clone(),
                })
            }
            Request::MediaServerSyncNow { server_id } => {
                Command::MediaServer(MediaServerCommand::SyncNow {
                    server_id: *server_id,
                })
            }
            Request::MediaServerAcceptChanges { server_id } => {
                Command::MediaServer(MediaServerCommand::AcceptChanges {
                    server_id: *server_id,
                })
            }
            Request::MediaServerStatus { server_id } => {
                Command::MediaServer(MediaServerCommand::Status {
                    server_id: *server_id,
                })
            }
            Request::StremioStatus => Command::MediaServer(MediaServerCommand::StremioStatus),
            Request::TraktStatus => Command::MediaServer(MediaServerCommand::TraktStatus),
            Request::TraktSignInStart { client_id } => {
                Command::MediaServer(MediaServerCommand::TraktSignInStart {
                    client_id: client_id.clone(),
                })
            }
            Request::TraktSignInPoll { sign_in_id } => {
                Command::MediaServer(MediaServerCommand::TraktSignInPoll {
                    sign_in_id: *sign_in_id,
                })
            }
            Request::TraktSyncNow => Command::MediaServer(MediaServerCommand::TraktSyncNow),
            Request::TraktDisconnect => Command::MediaServer(MediaServerCommand::TraktDisconnect),
            Request::GetStremioSettings => Command::GetStremioSettings,
            Request::SetStremioSettings(s) => Command::SetStremioSettings(*s),
            Request::GetWebSettings => Command::GetWebSettings,
            Request::SetWebSettings(s) => Command::SetWebSettings(s.clone()),
            Request::WebStatus => Command::WebStatus,
            Request::SetPause { minutes } => Command::SetPause { minutes: *minutes },
            Request::ReportSite {
                browser,
                helper,
                host,
            } => Command::ReportSite {
                browser: browser.clone(),
                helper: *helper,
                host: host.clone(),
            },
            Request::ImportFile { path, kind } => Command::Import(ImportCommand::Start {
                path: path.clone(),
                kind: *kind,
            }),
            Request::ImportStatus { id } => Command::Import(ImportCommand::Status { id: *id }),
            Request::ListImports => Command::Import(ImportCommand::List),
            Request::CancelImport { id } => Command::Import(ImportCommand::Cancel { id: *id }),
            Request::RemoveImport { id } => Command::Import(ImportCommand::Remove { id: *id }),
            Request::ImportAcceptChanges { id } => {
                Command::Import(ImportCommand::AcceptChanges { id: *id })
            }
            Request::ListMusicServices => Command::Music(MusicServiceCommand::List),
            Request::AddMusicService {
                kind,
                display_name,
                client_id,
                username,
                api_key,
            } => Command::Music(MusicServiceCommand::Add {
                kind: *kind,
                display_name: display_name.clone(),
                client_id: client_id.clone(),
                username: username.clone(),
                api_key: api_key.clone(),
            }),
            Request::RemoveMusicService { service_id } => {
                Command::Music(MusicServiceCommand::Remove {
                    service_id: *service_id,
                })
            }
            Request::SetMusicServiceEnabled {
                service_id,
                enabled,
            } => Command::Music(MusicServiceCommand::SetEnabled {
                service_id: *service_id,
                enabled: *enabled,
            }),
            Request::ConfigureMusicService {
                service_id,
                display_name,
                client_id,
                api_key,
            } => Command::Music(MusicServiceCommand::Configure {
                service_id: *service_id,
                display_name: display_name.clone(),
                client_id: client_id.clone(),
                api_key: api_key.clone(),
            }),
            Request::SpotifySignInStart { service_id } => {
                Command::Music(MusicServiceCommand::SignInStart {
                    service_id: *service_id,
                })
            }
            Request::SpotifySignInPoll {
                service_id,
                sign_in_id,
            } => Command::Music(MusicServiceCommand::SignInPoll {
                service_id: *service_id,
                sign_in_id: *sign_in_id,
            }),
            Request::TestMusicService { service_id } => Command::Music(MusicServiceCommand::Test {
                service_id: *service_id,
            }),
            Request::MusicServiceSyncNow { service_id } => {
                Command::Music(MusicServiceCommand::SyncNow {
                    service_id: *service_id,
                })
            }
            Request::MusicServiceStatus { service_id } => {
                Command::Music(MusicServiceCommand::Status {
                    service_id: *service_id,
                })
            }
            Request::CleanupRun => Command::CleanupRun,
            Request::SetMark {
                subject_id,
                status,
                rating,
            } => Command::SetMark {
                subject_id: *subject_id,
                status: *status,
                rating: *rating,
            },
            Request::SaveBook { id, book } => Command::SaveBook {
                id: *id,
                book: book.clone(),
            },
            Request::DeleteBook { id } => Command::DeleteBook { id: *id },
            Request::SetLetterboxdSent { subject_ids, sent } => Command::SetLetterboxdSent {
                subject_ids: subject_ids.clone(),
                sent: *sent,
            },
            Request::ReadLetterboxdFile { path, offset } => Command::ReadLetterboxdFile {
                path: path.clone(),
                offset: *offset,
            },
            Request::ImportLetterboxd { movies } => Command::ImportLetterboxd {
                movies: movies.clone(),
            },
            Request::ReadListFile {
                source,
                path,
                offset,
            } => Command::ReadListFile {
                source: *source,
                path: path.clone(),
                offset: *offset,
            },
            Request::ImportList { source, path, keys } => Command::ImportList {
                source: *source,
                path: path.clone(),
                keys: keys.clone(),
            },
            _ => return None,
        })
    }
}

/// The data requests, as handed to [`crate::EngineApi::query`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataQuery {
    DbInfo,
    Devices,
    Sources,
    Categories,
    Subjects(SubjectQuery),
    Spans(SpanQuery),
    Span {
        id: i64,
    },
    Totals(TotalsQuery),
    ReportTotals(TotalsQuery),
    ActivityDaily(ActivityDailyQuery),
    GameCandidates,
    Games(GameQuery),
    GamesDaily(GamesDailyQuery),
    MediaDaily(MediaDailyQuery),
    MediaSessions(MediaSessionsQuery),
    MediaViewsDaily(MediaViewsDailyQuery),
    MediaLibrary(MediaLibraryQuery),
    SongCovers(SongCoversQuery),
    /// What a clean-up would delete (protocol 15).
    CleanupPreview,
    /// Protocol 16.
    Books(BookQuery),
    Book {
        id: i64,
    },
    NextEpisodes(NextEpisodesQuery),
    /// Protocol 17.
    Letterboxd(LetterboxdQuery),
    /// Protocol 18.
    ImportedTitle {
        subject_id: i64,
    },
}

impl DataQuery {
    /// The data query a request asks for, or `None` for the other requests.
    pub fn from_request(request: &Request) -> Option<DataQuery> {
        Some(match request {
            Request::GetDbInfo => DataQuery::DbInfo,
            Request::ListDevices => DataQuery::Devices,
            Request::ListSources => DataQuery::Sources,
            Request::ListCategories => DataQuery::Categories,
            Request::ListSubjects(q) => DataQuery::Subjects(q.clone()),
            Request::ListSpans(q) => DataQuery::Spans(q.clone()),
            Request::GetSpan { id } => DataQuery::Span { id: *id },
            Request::GetTotals(q) => DataQuery::Totals(q.clone()),
            Request::ReportTotals(q) => DataQuery::ReportTotals(q.clone()),
            Request::ActivityDaily(q) => DataQuery::ActivityDaily(q.clone()),
            Request::ListGameCandidates => DataQuery::GameCandidates,
            Request::ListGames(q) => DataQuery::Games(q.clone()),
            Request::GamesDaily(q) => DataQuery::GamesDaily(q.clone()),
            Request::MediaDaily(q) => DataQuery::MediaDaily(q.clone()),
            Request::MediaSessions(q) => DataQuery::MediaSessions(q.clone()),
            Request::MediaViewsDaily(q) => DataQuery::MediaViewsDaily(q.clone()),
            Request::ListMedia(q) => DataQuery::MediaLibrary(q.clone()),
            Request::GetSongCovers(q) => DataQuery::SongCovers(q.clone()),
            Request::CleanupPreview => DataQuery::CleanupPreview,
            Request::ListBooks(q) => DataQuery::Books(q.clone()),
            Request::GetBook { id } => DataQuery::Book { id: *id },
            Request::ListNextEpisodes(q) => DataQuery::NextEpisodes(*q),
            Request::ListLetterboxd(q) => DataQuery::Letterboxd(*q),
            Request::GetImportedTitle { subject_id } => DataQuery::ImportedTitle {
                subject_id: *subject_id,
            },
            Request::Hello { .. }
            | Request::Ping
            | Request::GetStatus
            | Request::Shutdown
            | Request::SetSubjectExcluded { .. }
            | Request::EditHistory(_)
            | Request::GetSettings
            | Request::SetSettings { .. }
            | Request::AnswerGameCandidate { .. }
            | Request::MarkAsGame { .. }
            | Request::UnmarkGame { .. }
            | Request::GetGamesSettings
            | Request::SetGamesSettings { .. }
            | Request::GamelobbyStatus
            | Request::GamelobbySyncNow
            | Request::GamelobbyAcceptChanges
            | Request::GamelobbyCoverFiles { .. }
            | Request::GetMediaSettings
            | Request::SetMediaSettings(_)
            | Request::MediaStatus
            | Request::ListMediaServers
            | Request::AddMediaServer { .. }
            | Request::RemoveMediaServer { .. }
            | Request::SetMediaServerEnabled { .. }
            | Request::TestMediaServer { .. }
            | Request::JellyfinSignIn { .. }
            | Request::PlexPinStart { .. }
            | Request::PlexPinPoll { .. }
            | Request::PlexSetToken { .. }
            | Request::MediaServerSyncNow { .. }
            | Request::MediaServerAcceptChanges { .. }
            | Request::MediaServerStatus { .. }
            | Request::GetStremioSettings
            | Request::SetStremioSettings(_)
            | Request::StremioStatus
            | Request::GetWebSettings
            | Request::SetWebSettings(_)
            | Request::WebStatus
            | Request::SetPause { .. }
            | Request::ReportSite { .. }
            | Request::TraktStatus
            | Request::TraktSignInStart { .. }
            | Request::TraktSignInPoll { .. }
            | Request::TraktSyncNow
            | Request::TraktDisconnect
            | Request::ImportFile { .. }
            | Request::ImportStatus { .. }
            | Request::ListImports
            | Request::CancelImport { .. }
            | Request::RemoveImport { .. }
            | Request::ImportAcceptChanges { .. }
            | Request::ListMusicServices
            | Request::AddMusicService { .. }
            | Request::RemoveMusicService { .. }
            | Request::SetMusicServiceEnabled { .. }
            | Request::ConfigureMusicService { .. }
            | Request::SpotifySignInStart { .. }
            | Request::SpotifySignInPoll { .. }
            | Request::TestMusicService { .. }
            | Request::MusicServiceSyncNow { .. }
            | Request::MusicServiceStatus { .. }
            | Request::CleanupRun
            | Request::SetMark { .. }
            | Request::SaveBook { .. }
            | Request::DeleteBook { .. }
            | Request::SetLetterboxdSent { .. }
            | Request::ReadLetterboxdFile { .. }
            | Request::ImportLetterboxd { .. }
            | Request::ReadListFile { .. }
            | Request::ImportList { .. } => {
                return None;
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello {
        protocol_version: u32,
        engine_version: String,
    },
    Pong,
    Status(EngineStatus),
    ShuttingDown,
    DbInfo(DbInfo),
    Devices {
        items: Vec<DeviceRecord>,
    },
    Sources {
        items: Vec<SourceRecord>,
    },
    Categories {
        items: Vec<CategoryRecord>,
    },
    Subjects(Page<SubjectRecord>),
    Spans(Page<SpanRecord>),
    Span(Box<SpanDetail>),
    Totals(Totals),
    ReportTotals(ReportTotals),
    ActivityDaily {
        durations_ms: Vec<i64>,
    },
    /// Answer to `set_subject_excluded`: the subject after the change.
    Subject(SubjectRecord),
    /// Answer to `get_settings` / `set_settings`.
    Settings(Settings),
    GameCandidates {
        items: Vec<GameCandidateRecord>,
    },
    /// Answer to `answer_game_candidate`.
    GameCandidate(GameCandidateRecord),
    Games(Page<GameSummary>),
    GamesDaily(GamesDaily),
    GamesSettings(GamesSettings),
    #[serde(rename = "gamelobby_status")]
    GameLobbyStatus(GameLobbyStatus),
    #[serde(rename = "gamelobby_cover_files")]
    GameLobbyCoverFiles {
        files: Vec<String>,
    },
    MediaDaily(MediaDaily),
    MediaSessions(Page<MediaSessionRecord>),
    MediaSettings(MediaSettings),
    MediaStatus(MediaStatus),
    MediaServers {
        items: Vec<MediaServerRecord>,
    },
    MediaServer(Box<MediaServerRecord>),
    MediaServerTest(MediaServerTest),
    PlexPin(PlexPin),
    PlexPinStatus(Box<PlexPinStatus>),
    StremioSettings(StremioSettings),
    StremioStatus(StremioStatus),
    WebSettings(WebSettings),
    WebStatus(WebStatus),
    /// Answer to `report_site`: whether websites are recorded at all.
    SiteReported {
        recording: bool,
    },
    /// Answer to `import_file`, `import_status`, `cancel_import`,
    /// `import_accept_changes`.
    Import(Box<ImportRecord>),
    /// Answer to `list_imports` / `remove_import`: newest first.
    Imports {
        items: Vec<ImportRecord>,
    },
    MediaViewsDaily(MediaViewsDaily),
    /// Answer to `list_media` (protocol 13).
    MediaLibrary(Page<MediaLibraryRow>),
    MusicServices {
        items: Vec<MusicServiceRecord>,
    },
    MusicService(Box<MusicServiceRecord>),
    MusicServiceTest(MusicServiceTest),
    SpotifySignIn(SpotifySignIn),
    SpotifySignInStatus(Box<SpotifySignInStatus>),
    TraktStatus(TraktStatus),
    TraktSignIn(TraktSignIn),
    TraktSignInStatus(TraktSignInStatus),
    /// Answer to `get_song_covers` (protocol 10).
    SongCovers(SongCovers),
    /// Answer to `cleanup_preview` (protocol 15).
    CleanupPreview(CleanupPreview),
    /// Answer to `cleanup_run` (protocol 15).
    CleanupDone(CleanupResult),
    /// Answer to `set_mark` (protocol 16).
    Mark(Mark),
    /// Answer to `list_books` (protocol 16).
    Books(Page<Book>),
    /// Answer to `get_book` / `save_book` (protocol 16).
    Book(Book),
    /// Answer to `delete_book` (protocol 16).
    BookDeleted {
        id: i64,
    },
    /// Answer to `list_next_episodes` (protocol 16).
    NextEpisodes(NextEpisodes),
    /// Answer to `list_letterboxd` (protocol 17).
    Letterboxd(Page<LetterboxdMovie>),
    /// Answer to `set_letterboxd_sent` (protocol 17).
    LetterboxdSent {
        count: u64,
    },
    /// Answer to `read_letterboxd_file` (protocol 17).
    LetterboxdFile(Page<LetterboxdFileMovie>),
    /// Answer to `import_letterboxd` (protocol 17).
    LetterboxdImported(LetterboxdImported),
    /// Answer to `read_list_file` (protocol 18).
    ListFile(ListFile),
    /// Answer to `import_list` (protocol 18).
    ListImported(LetterboxdImported),
    /// Answer to `get_imported_title` (protocol 18).
    ImportedTitle(ImportedTitle),
    Error {
        code: ErrorCode,
        message: String,
        /// Set with [`ErrorCode::ProtocolMismatch`]: the protocol version the
        /// engine speaks. Omitted from the wire when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supported_version: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStatus {
    pub engine_version: String,
    pub uptime_secs: u64,
    pub pid: u32,
    pub db_schema_version: i64,
    pub provider_count: usize,
    /// When the user's pause of tracking ends; `None`: not paused.
    #[serde(default)]
    pub paused_until_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    ProtocolMismatch,
    HandshakeRequired,
    /// Malformed request or invalid parameters (e.g. `limit` > 500).
    BadRequest,
    /// The requested item does not exist.
    NotFound,
    /// The data store is not available (engine starting or stopping, or a
    /// query timed out). Retrying later may succeed.
    Unavailable,
    /// The response would exceed the frame limit; ask for a smaller page.
    ResponseTooLarge,
    /// Unexpected engine-side failure (details are in the engine log).
    Internal,
    /// The request conflicts with the current state (e.g. a game candidate
    /// that was already answered).
    Conflict,
}

impl Response {
    /// An error response without `supported_version`.
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Response::Error {
            code,
            message: message.into(),
            supported_version: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format_is_stable() {
        assert_eq!(
            serde_json::to_string(&Request::Ping).unwrap(),
            r#"{"type":"ping"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Hello {
                protocol_version: 1,
                client: "x".into()
            })
            .unwrap(),
            r#"{"type":"hello","protocol_version":1,"client":"x"}"#
        );
        let status = Response::Status(EngineStatus {
            engine_version: "1".into(),
            uptime_secs: 2,
            pid: 3,
            db_schema_version: 4,
            provider_count: 5,
            paused_until_ms: None,
        });
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), status);
        assert!(json.starts_with(r#"{"type":"status","engine_version":"1""#));
    }

    #[test]
    fn error_supported_version_is_optional_on_the_wire() {
        let plain = Response::Error {
            code: ErrorCode::BadRequest,
            message: "m".into(),
            supported_version: None,
        };
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"type":"error","code":"bad_request","message":"m"}"#
        );
        let parsed: Response =
            serde_json::from_str(r#"{"type":"error","code":"bad_request","message":"m"}"#).unwrap();
        assert_eq!(parsed, plain);

        let mismatch = Response::Error {
            code: ErrorCode::ProtocolMismatch,
            message: "m".into(),
            supported_version: Some(1),
        };
        let json = serde_json::to_string(&mismatch).unwrap();
        assert!(json.ends_with(r#""supported_version":1}"#), "{json}");
        assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), mismatch);
    }

    #[test]
    fn unknown_request_is_an_error() {
        assert!(serde_json::from_str::<Request>(r#"{"type":"format_c"}"#).is_err());
    }

    #[test]
    fn data_requests_use_inline_fields_and_defaults() {
        let r: Request =
            serde_json::from_str(r#"{"type":"list_spans","kind":"app_foreground","limit":5}"#)
                .unwrap();
        let Request::ListSpans(q) = &r else {
            panic!("{r:?}")
        };
        assert_eq!(q.kind, Some(twologit_core::ActivityKind::AppForeground));
        assert_eq!((q.limit, q.offset), (5, 0));
        assert_eq!(
            serde_json::to_string(&Request::GetSpan { id: 7 }).unwrap(),
            r#"{"type":"get_span","id":7}"#
        );
        let r: Request = serde_json::from_str(r#"{"type":"list_subjects"}"#).unwrap();
        assert_eq!(r, Request::ListSubjects(SubjectQuery::default()));
        let r: Request = serde_json::from_str(
            r#"{"type":"get_totals","from_ms":0,"to_ms":10,"group_by":"subject"}"#,
        )
        .unwrap();
        assert!(matches!(
            DataQuery::from_request(&r),
            Some(DataQuery::Totals(_))
        ));
        assert_eq!(DataQuery::from_request(&Request::Ping), None);
        // Unknown enum values are rejected.
        assert!(
            serde_json::from_str::<Request>(r#"{"type":"list_spans","kind":"sleeping"}"#).is_err()
        );
        assert_eq!(
            serde_json::to_string(&Response::Devices { items: vec![] }).unwrap(),
            r#"{"type":"devices","items":[]}"#
        );
    }

    #[test]
    fn game_requests_wire_format() {
        let r: Request = serde_json::from_str(
            r#"{"type":"answer_game_candidate","candidate_id":3,"answer":{"kind":"same_as","game_subject_id":9}}"#,
        )
        .unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::AnswerGameCandidate {
                candidate_id: 3,
                answer: CandidateAnswer::SameAs { game_subject_id: 9 }
            })
        );
        let r: Request = serde_json::from_str(r#"{"type":"mark_as_game","subject_id":5}"#).unwrap();
        assert_eq!(
            r,
            Request::MarkAsGame {
                subject_id: 5,
                name: None
            }
        );
        let r: Request =
            serde_json::from_str(r#"{"type":"set_games_settings","source":"gamelobby"}"#).unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::SetGamesSettings {
                source: GameSource::Gamelobby
            })
        );
        assert!(
            serde_json::from_str::<Request>(r#"{"type":"set_games_settings","source":"x"}"#)
                .is_err()
        );
        let r: Request =
            serde_json::from_str(r#"{"type":"games_daily","from_ms":0,"to_ms":5}"#).unwrap();
        assert!(matches!(
            DataQuery::from_request(&r),
            Some(DataQuery::GamesDaily(GamesDailyQuery {
                subject_id: None,
                ..
            }))
        ));
        let r: Request = serde_json::from_str(r#"{"type":"list_games"}"#).unwrap();
        assert_eq!(
            DataQuery::from_request(&r),
            Some(DataQuery::Games(GameQuery::default()))
        );
        for t in [
            "list_game_candidates",
            "get_games_settings",
            "gamelobby_status",
            "gamelobby_sync_now",
            "gamelobby_accept_changes",
        ] {
            let r: Request = serde_json::from_str(&format!(r#"{{"type":"{t}"}}"#)).unwrap();
            assert!(
                DataQuery::from_request(&r).is_some() != Command::from_request(&r).is_some(),
                "{t}"
            );
        }
        let status = Response::GameLobbyStatus(Default::default());
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.starts_with(r#"{"type":"gamelobby_status""#), "{json}");
        assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), status);
        assert_eq!(
            serde_json::to_string(&ErrorCode::Conflict).unwrap(),
            "\"conflict\""
        );
    }

    #[test]
    fn media_requests_wire_format() {
        let r: Request = serde_json::from_str(
            r#"{"type":"media_daily","from_ms":0,"to_ms":5,"media_types":["video"]}"#,
        )
        .unwrap();
        assert!(matches!(
            DataQuery::from_request(&r),
            Some(DataQuery::MediaDaily(MediaDailyQuery { ref media_types, .. }))
                if media_types == &[twologit_core::query::MediaType::Video]
        ));
        let r: Request = serde_json::from_str(
            r#"{"type":"media_sessions","subject_id":4,"from_ms":0,"to_ms":5}"#,
        )
        .unwrap();
        assert!(matches!(
            DataQuery::from_request(&r),
            Some(DataQuery::MediaSessions(MediaSessionsQuery {
                subject_id: 4,
                limit: 100,
                ..
            }))
        ));
        let r: Request = serde_json::from_str(
            r#"{"type":"set_media_settings","media_controls":false,"local_players":true,"mpc_web":true,"mpc_web_port":13579}"#,
        )
        .unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::SetMediaSettings(MediaSettings {
                media_controls: false,
                local_players: true,
                mpc_web: true,
                mpc_web_port: 13579,
                // Absent (protocol 9 pages): keeps the current value.
                song_covers: None,
            }))
        );
        // All four fields are required.
        assert!(
            serde_json::from_str::<Request>(r#"{"type":"set_media_settings","mpc_web":true}"#)
                .is_err()
        );
        for t in ["get_media_settings", "media_status"] {
            let r: Request = serde_json::from_str(&format!(r#"{{"type":"{t}"}}"#)).unwrap();
            assert!(Command::from_request(&r).is_some(), "{t}");
            assert!(DataQuery::from_request(&r).is_none(), "{t}");
        }
        let status = Response::MediaStatus(MediaStatus::default());
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.starts_with(r#"{"type":"media_status""#), "{json}");
        assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), status);
    }

    #[test]
    fn media_server_requests_wire_format() {
        let r: Request = serde_json::from_str(
            r#"{"type":"jellyfin_sign_in","server_id":1,"username":"me","password":"pw"}"#,
        )
        .unwrap();
        assert!(
            !format!("{r:?}").contains("\"pw\""),
            "the password is never printed"
        );
        let Some(Command::MediaServer(MediaServerCommand::JellyfinSignIn { password, .. })) =
            Command::from_request(&r)
        else {
            panic!("{r:?}")
        };
        assert_eq!(password.expose(), "pw");
        let r: Request = serde_json::from_str(
            r#"{"type":"add_media_server","kind":"plex","base_url":"10.0.0.2:32400"}"#,
        )
        .unwrap();
        assert!(matches!(
            Command::from_request(&r),
            Some(Command::MediaServer(MediaServerCommand::Add {
                kind: MediaServerKind::Plex,
                display_name: None,
                ..
            }))
        ));
        assert!(
            serde_json::from_str::<Request>(
                r#"{"type":"add_media_server","kind":"stremio","base_url":"x"}"#
            )
            .is_err()
        );
        for t in [
            "list_media_servers",
            "get_stremio_settings",
            "stremio_status",
        ] {
            let r: Request = serde_json::from_str(&format!(r#"{{"type":"{t}"}}"#)).unwrap();
            assert!(Command::from_request(&r).is_some(), "{t}");
            assert!(DataQuery::from_request(&r).is_none(), "{t}");
        }
        let r: Request = serde_json::from_str(
            r#"{"type":"set_stremio_settings","enabled":true,"port":47710,"cinemeta":false}"#,
        )
        .unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::SetStremioSettings(StremioSettings {
                enabled: true,
                port: 47710,
                cinemeta: false,
                calendar: false,
            }))
        );
        let status = Response::StremioStatus(StremioStatus::default());
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.starts_with(r#"{"type":"stremio_status""#), "{json}");
    }

    #[test]
    fn protocol_16_wire_format() {
        use twologit_core::query::BookSort;
        let r: Request = serde_json::from_str(
            r#"{"type":"set_mark","subject_id":12,"status":"finished","rating":9}"#,
        )
        .unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::SetMark {
                subject_id: 12,
                status: Some(MarkStatus::Finished),
                rating: Some(9)
            })
        );
        let r: Request = serde_json::from_str(
            r#"{"type":"set_mark","subject_id":12,"status":null,"rating":null}"#,
        )
        .unwrap();
        assert!(matches!(
            r,
            Request::SetMark {
                status: None,
                rating: None,
                ..
            }
        ));
        let r: Request = serde_json::from_str(
            r#"{"type":"list_books","status":null,"search":null,"sort":"author","limit":50,"offset":0}"#,
        )
        .unwrap();
        match DataQuery::from_request(&r) {
            Some(DataQuery::Books(q)) => assert_eq!((q.sort, q.limit), (BookSort::Author, 50)),
            other => panic!("{other:?}"),
        }
        let r: Request = serde_json::from_str(r#"{"type":"get_book","id":3}"#).unwrap();
        assert_eq!(DataQuery::from_request(&r), Some(DataQuery::Book { id: 3 }));
        let r: Request =
            serde_json::from_str(r#"{"type":"save_book","id":null,"book":{"title":"Dune"}}"#)
                .unwrap();
        assert!(matches!(
            Command::from_request(&r),
            Some(Command::SaveBook { id: None, .. })
        ));
        let r: Request = serde_json::from_str(r#"{"type":"delete_book","id":3}"#).unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::DeleteBook { id: 3 })
        );
        let r: Request = serde_json::from_str(
            r#"{"type":"list_next_episodes","from_ms":1,"to_ms":2,"first_per_show":true,"limit":50}"#,
        )
        .unwrap();
        assert!(matches!(
            DataQuery::from_request(&r),
            Some(DataQuery::NextEpisodes(_))
        ));
        for (response, start) in [
            (
                Response::BookDeleted { id: 3 },
                r#"{"type":"book_deleted","id":3}"#,
            ),
            (
                Response::Mark(Mark {
                    subject_id: 12,
                    status: None,
                    rating: Some(9),
                    updated_utc_ms: 5,
                }),
                r#"{"type":"mark","subject_id":12,"status":null,"rating":9,"updated_utc_ms":5}"#,
            ),
            (
                Response::NextEpisodes(NextEpisodes::default()),
                r#"{"type":"next_episodes","items":[],"show_count":0,"received_utc_ms":null,"fetched_utc_ms":null}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&response).unwrap(), start);
        }
    }

    #[test]
    fn letterboxd_wire_format() {
        let r: Request = serde_json::from_str(r#"{"type":"list_letterboxd","sent":true}"#).unwrap();
        let Some(DataQuery::Letterboxd(q)) = DataQuery::from_request(&r) else {
            panic!("{r:?}");
        };
        assert_eq!((q.sent, q.offset), (true, 0));
        let r: Request = serde_json::from_str(
            r#"{"type":"set_letterboxd_sent","subject_ids":[1,2],"sent":false}"#,
        )
        .unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::SetLetterboxdSent {
                subject_ids: vec![1, 2],
                sent: false
            })
        );
        assert_eq!(
            serde_json::to_string(&Response::LetterboxdSent { count: 2 }).unwrap(),
            r#"{"type":"letterboxd_sent","count":2}"#
        );
        let r: Request = serde_json::from_str(
            r#"{"type":"read_letterboxd_file","path":"C:\\Users\\me\\data.zip"}"#,
        )
        .unwrap();
        assert!(!format!("{r:?}").contains("data.zip"), "redacted");
        assert!(r.is_network() && DataQuery::from_request(&r).is_none());
        assert!(matches!(
            Command::from_request(&r),
            Some(Command::ReadLetterboxdFile { offset: 0, .. })
        ));
        let r: Request = serde_json::from_str(
            r#"{"type":"import_letterboxd","movies":[{"title":"Film","watched":true}]}"#,
        )
        .unwrap();
        assert!(matches!(
            Command::from_request(&r),
            Some(Command::ImportLetterboxd { movies }) if movies[0].dates.is_empty()
        ));
        assert_eq!(
            serde_json::to_string(&Response::LetterboxdImported(Default::default())).unwrap(),
            r#"{"type":"letterboxd_imported","added":0,"updated":0,"unchanged":0}"#
        );
    }

    #[test]
    fn import_requests_wire_format() {
        let r: Request =
            serde_json::from_str(r#"{"type":"import_file","path":"C:\\Users\\me\\data.zip"}"#)
                .unwrap();
        assert!(
            !format!("{r:?}").contains("data.zip"),
            "the path is redacted"
        );
        let Some(Command::Import(ImportCommand::Start { path, kind })) = Command::from_request(&r)
        else {
            panic!("{r:?}")
        };
        assert_eq!(
            (path.expose(), kind),
            (r"C:\Users\me\data.zip", ImportHint::Auto)
        );
        let r: Request =
            serde_json::from_str(r#"{"type":"import_file","path":"x","kind":"youtube"}"#).unwrap();
        assert!(matches!(
            r,
            Request::ImportFile {
                kind: ImportHint::Youtube,
                ..
            }
        ));
        for (t, slow) in [
            (r#"{"type":"import_status","id":1}"#, false),
            (r#"{"type":"list_imports"}"#, false),
            (r#"{"type":"cancel_import","id":1}"#, false),
            (r#"{"type":"remove_import","id":1}"#, true),
            (r#"{"type":"import_accept_changes","id":1}"#, true),
        ] {
            let r: Request = serde_json::from_str(t).unwrap();
            assert!(Command::from_request(&r).is_some(), "{t}");
            assert!(DataQuery::from_request(&r).is_none(), "{t}");
            assert_eq!(r.is_network(), slow, "{t}");
        }
        let r: Request =
            serde_json::from_str(r#"{"type":"media_views_daily","from_ms":0,"to_ms":1}"#).unwrap();
        assert!(matches!(
            DataQuery::from_request(&r),
            Some(DataQuery::MediaViewsDaily(_))
        ));
        let json = serde_json::to_string(&Response::Imports { items: vec![] }).unwrap();
        assert_eq!(json, r#"{"type":"imports","items":[]}"#);
    }

    #[test]
    fn library_and_merge_wire_format() {
        let r: Request =
            serde_json::from_str(r#"{"type":"list_media","level":"item","limit":5}"#).unwrap();
        assert!(Command::from_request(&r).is_none());
        let Some(DataQuery::MediaLibrary(q)) = DataQuery::from_request(&r) else {
            panic!("{r:?}")
        };
        assert_eq!((q.limit, q.offset), (5, 0));
        let json = serde_json::to_value(Response::MediaLibrary(Page {
            items: vec![],
            total: 0,
            limit: 5,
            offset: 0,
        }))
        .unwrap();
        assert_eq!(json["type"], "media_library");
        let r: Request = serde_json::from_str(
            r#"{"type":"edit_history","action":"merge","subject_id":1,"into_subject_id":2}"#,
        )
        .unwrap();
        assert!(Command::from_request(&r).is_some());
        assert!(DataQuery::from_request(&r).is_none());
    }

    #[test]
    fn write_requests_wire_format() {
        let r: Request = serde_json::from_str(
            r#"{"type":"set_subject_excluded","subject_id":12,"excluded":true}"#,
        )
        .unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::SetSubjectExcluded {
                subject_id: 12,
                excluded: true
            })
        );
        assert_eq!(DataQuery::from_request(&r), None);
        // Both fields are required and typed.
        for bad in [
            r#"{"type":"set_subject_excluded","subject_id":12}"#,
            r#"{"type":"set_subject_excluded","subject_id":"12","excluded":true}"#,
            r#"{"type":"set_settings"}"#,
            r#"{"type":"set_settings","idle_threshold_secs":-1}"#,
        ] {
            assert!(serde_json::from_str::<Request>(bad).is_err(), "{bad}");
        }
        let r: Request =
            serde_json::from_str(r#"{"type":"set_settings","idle_threshold_secs":600}"#).unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::SetSettings {
                idle_threshold_secs: 600
            })
        );
        assert_eq!(
            serde_json::to_string(&Request::GetSettings).unwrap(),
            r#"{"type":"get_settings"}"#
        );
        assert_eq!(Command::from_request(&Request::Ping), None);
        let settings = Response::Settings(Settings {
            idle_threshold_secs: 300,
            idle_threshold_min_secs: 60,
            idle_threshold_max_secs: 3600,
        });
        assert_eq!(
            serde_json::to_string(&settings).unwrap(),
            r#"{"type":"settings","idle_threshold_secs":300,"idle_threshold_min_secs":60,"idle_threshold_max_secs":3600}"#
        );
    }

    #[test]
    fn music_service_requests_wire_format() {
        let r: Request = serde_json::from_str(
            r#"{"type":"add_music_service","kind":"lastfm","username":"me","api_key":"0123456789abcdef0123456789abcdef"}"#,
        )
        .unwrap();
        assert!(
            !format!("{r:?}").contains("0123456789abcdef"),
            "the API key is never printed"
        );
        let Some(Command::Music(MusicServiceCommand::Add {
            kind,
            username,
            api_key,
            client_id,
            display_name,
        })) = Command::from_request(&r)
        else {
            panic!("{r:?}")
        };
        assert_eq!(kind, MusicServiceKind::Lastfm);
        assert_eq!(username.as_deref(), Some("me"));
        assert_eq!(
            api_key.unwrap().expose(),
            "0123456789abcdef0123456789abcdef"
        );
        assert!(client_id.is_none() && display_name.is_none());
        let r: Request = serde_json::from_str(
            r#"{"type":"spotify_sign_in_poll","service_id":2,"sign_in_id":7}"#,
        )
        .unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::Music(MusicServiceCommand::SignInPoll {
                service_id: 2,
                sign_in_id: 7
            }))
        );
        assert!(DataQuery::from_request(&r).is_none());
        for t in [
            "test_music_service",
            "music_service_sync_now",
            "music_service_status",
            "remove_music_service",
            "spotify_sign_in_start",
        ] {
            let r: Request =
                serde_json::from_str(&format!(r#"{{"type":"{t}","service_id":1}}"#)).unwrap();
            assert!(
                matches!(Command::from_request(&r), Some(Command::Music(_))),
                "{t}"
            );
            assert_eq!(
                r.is_network(),
                matches!(t, "test_music_service" | "music_service_sync_now"),
                "{t}"
            );
        }
        let r: Request = serde_json::from_str(r#"{"type":"list_music_services"}"#).unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::Music(MusicServiceCommand::List))
        );
        assert!(
            serde_json::from_str::<Request>(r#"{"type":"add_music_service","kind":"tidal"}"#)
                .is_err()
        );
        let json = serde_json::to_string(&Response::MusicServices { items: vec![] }).unwrap();
        assert_eq!(json, r#"{"type":"music_services","items":[]}"#);
        let test = Response::MusicServiceTest(MusicServiceTest::default());
        assert!(
            serde_json::to_string(&test)
                .unwrap()
                .starts_with(r#"{"type":"music_service_test""#)
        );
        assert_eq!(PROTOCOL_VERSION, 18);
        let pause = serde_json::to_string(&Request::SetPause { minutes: Some(60) }).unwrap();
        assert_eq!(pause, r#"{"type":"set_pause","minutes":60}"#);
    }

    #[test]
    fn cleanup_wire_forms() {
        let r: Request = serde_json::from_str(r#"{"type":"cleanup_preview"}"#).unwrap();
        assert_eq!(DataQuery::from_request(&r), Some(DataQuery::CleanupPreview));
        assert_eq!(Command::from_request(&r), None);
        assert!(r.is_network());
        let r: Request = serde_json::from_str(r#"{"type":"cleanup_run"}"#).unwrap();
        assert_eq!(Command::from_request(&r), Some(Command::CleanupRun));
        assert_eq!(DataQuery::from_request(&r), None);
        assert!(r.is_network());
        let entries = twologit_core::query::CleanupCounts {
            app_foreground: 1,
            web_active: 2,
            app_running: 3,
            total: 6,
        };
        let preview = Response::CleanupPreview(CleanupPreview {
            entries,
            db_file_bytes: 4096,
        });
        assert_eq!(
            serde_json::to_string(&preview).unwrap(),
            r#"{"type":"cleanup_preview","entries":{"app_foreground":1,"web_active":2,"app_running":3,"total":6},"db_file_bytes":4096}"#
        );
        let done = Response::CleanupDone(CleanupResult {
            deleted: entries,
            backup_path: None,
        });
        let json = serde_json::to_string(&done).unwrap();
        assert!(
            json.starts_with(r#"{"type":"cleanup_done","deleted":{"#),
            "{json}"
        );
        assert!(json.ends_with(r#""backup_path":null}"#), "{json}");
        assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), done);
    }

    #[test]
    fn web_wire_forms() {
        let r: Request = serde_json::from_str(
            r#"{"type":"report_site","browser":"firefox.exe","helper":7,"host":null}"#,
        )
        .unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::ReportSite {
                browser: "firefox.exe".into(),
                helper: 7,
                host: None
            })
        );
        assert_eq!(DataQuery::from_request(&r), None);
        let r: Request = serde_json::from_str(
            r#"{"type":"set_web_settings","enabled":true,"never":["bank.example"]}"#,
        )
        .unwrap();
        assert!(matches!(
            Command::from_request(&r),
            Some(Command::SetWebSettings(s)) if s.enabled && s.never == ["bank.example"]
        ));
        assert_eq!(
            serde_json::to_string(&Response::SiteReported { recording: false }).unwrap(),
            r#"{"type":"site_reported","recording":false}"#
        );
    }

    #[test]
    fn history_edit_wire_forms() {
        let r: Request = serde_json::from_str(
            r#"{"type":"edit_history","action":"set_hidden","span_id":7,"hidden":true}"#,
        )
        .unwrap();
        let edit = HistoryEdit::SetHidden {
            span_id: 7,
            hidden: true,
        };
        assert_eq!(Command::from_request(&r), Some(Command::EditHistory(edit)));
        assert_eq!(DataQuery::from_request(&r), None);
        for bad in [
            r#"{"type":"edit_history"}"#,
            r#"{"type":"edit_history","action":"erase","span_id":7}"#,
            r#"{"type":"edit_history","action":"set_hidden","span_id":7}"#,
        ] {
            assert!(serde_json::from_str::<Request>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn song_cover_wire_forms() {
        let r: Request =
            serde_json::from_str(r#"{"type":"get_song_covers","subject_ids":[3,4]}"#).unwrap();
        assert_eq!(
            DataQuery::from_request(&r),
            Some(DataQuery::SongCovers(SongCoversQuery {
                subject_ids: vec![3, 4]
            }))
        );
        assert_eq!(Command::from_request(&r), None);
        assert!(!r.is_network());
        assert!(serde_json::from_str::<Request>(r#"{"type":"get_song_covers"}"#).is_err());
        let r: Request = serde_json::from_str(
            r#"{"type":"set_media_settings","media_controls":true,"local_players":true,"mpc_web":false,"mpc_web_port":13579,"song_covers":false}"#,
        )
        .unwrap();
        assert!(matches!(
            Command::from_request(&r),
            Some(Command::SetMediaSettings(MediaSettings {
                song_covers: Some(false),
                ..
            }))
        ));
        let json = serde_json::to_string(&Response::SongCovers(SongCovers {
            items: vec![],
            deferred: vec![9],
        }))
        .unwrap();
        assert_eq!(json, r#"{"type":"song_covers","items":[],"deferred":[9]}"#);
    }
}
