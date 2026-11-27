# Progress

## Completed features

### Feature 1: Project foundation and architecture

* Cargo workspace (edition 2024): `core`, `storage`, `ipc`, `engine`, `dashboard`.
* Paths, TOML config (defaults, validation, unknown-key warnings, invalid-file fallback with backup, atomic writes), daily-rotating non-blocking file logging, panic hook.
* Provider trait, event sink and an empty provider registry.
* SQLite storage with WAL, migration runner (`PRAGMA user_version`), `app_meta` table and stable `device_id`.
* Named-pipe IPC (server and client) with handshake, size-limited framing, user-only ACL; requests `Ping`, `GetStatus`, `Shutdown`.
* Single-instance engine binary with clean shutdown (Ctrl+C or IPC).
* Tauri 2 dashboard shell that shows engine status.
* CI workflow (fmt, clippy, test on Windows).

### Feature 2: Core activity data model (with read-only data browser)

* Migration 0002 (STRICT tables): `devices`, `sources`, `categories` (8 built-ins), `subjects`, `subject_links`, `activity_spans`, `span_corrections`, `correction_history`, `tags`, `subject_tags`, `span_tags`, view `activity_effective`. See [adr/0002-activity-data-model.md](adr/0002-activity-data-model.md).
* Rust model in `twologit_core::activity` (enums with string mapping, `SubjectRef`, `SpanKey`, `SourceId`), privacy-restricted `ProviderMetadata`, real `ProviderEvent`s, query/record types in `twologit_core::query`.
* Single DB writer thread with batching, per-event savepoints, open-span checkpoint, crash recovery and shutdown close (`twologit_storage::WriterHandle`); user edits (corrections with history, exclusion, tags, categories) in `twologit_storage::edits`.
* Read-only queries incl. totals and derived background runtime (`twologit_storage::queries`) on a separate read-only connection.
* IPC protocol 2: `get_db_info`, `list_devices`, `list_sources`, `list_categories`, `list_subjects`, `list_spans`, `get_span`, `get_totals` (read-only, paginated). `engine_ctl` gained `db-info`, `devices`, `sources`, `categories`, `subjects`, `spans`, `span`, `totals`; `seed_demo` (storage example) fills a database with demo data.
* Dashboard read-only data browser (added at the user's request): Overview (engine + DB info, row counts), Totals (today / 7 days / custom, by kind or subject, background runtime marked derived), Spans (filters, pagination, detail panel with original vs effective values, correction, history, tags, metadata), Subjects (search, kind, include excluded), Devices, Sources, Categories. One allow-listed Tauri command per query; DOM rendering via `textContent` only; no polling timers (refresh on demand). `TWOLOGIT_DASHBOARD_VIEW` picks the start view (dev aid).

### Engine autostart and dashboard controls (pre-Feature 3, user request)

* The engine starts at Windows sign-in through a per-user Run entry (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `2LogIt` = `"<dashboard dir>\2logit-engine.exe" --autostart`; no admin rights). The dashboard is opened only to look at data; closing it never stops the engine.
* On by default: the first dashboard launch enables it and sets `HKCU\Software\2LogIt\AutostartInitialized` (DWORD 1); a later "off" in the dashboard sticks. A future installer will take over the enabling.
* Dashboard Settings view: "Start 2LogIt when I sign in" switch with status (on / off / switched off in Windows / path out of date with a Fix button / engine exe missing), engine status with Start engine / Stop engine (in-page confirmation). The engine-not-running error state of every view also offers Start engine.
* Engine accepts `--autostart` (logged at info) and logs and ignores unknown arguments.

### Feature 3: Windows application tracking

* Dashboard: per-app "Exclude" switch in Subjects (in-page confirmation; excluded apps stop being recorded and their history is hidden from totals) and an "Idle threshold" setting (1–60 min) in Settings.

* Provider `windows.apps` (`crates/engine/src/apps/`): `app_running` (first process creation -> last process exit, all processes of one executable in one span) and `app_foreground` (in front, unlocked, connected, awake, not idle). See [adr/0003-windows-app-tracking.md](adr/0003-windows-app-tracking.md).
* Detection: WinEvent hooks (foreground, minimize start/end, desktop switch) on a dedicated thread; 250 ms re-check (max 3 s) for windows activated before they are visible and for UWP frames; UWP apps resolved through ApplicationFrameHost's child window and identified by AUMID; Toolhelp snapshot every 60 s (only while a known app has no tracked process) for hidden/tray starts with the exact creation time; thread-pool exit waits with the exact exit time.
* Known applications = `application` subjects (persisted); built-in ignore list of shell/system hosts; explorer counts only for file windows; the dashboard is tracked like any app.
* Idle: `GetLastInputInfo`, `[tracking] idle_threshold_secs` (default 300, 60..=3600), 30 s checks only while a foreground span is open, backdated to the last input, 5 s checks while idle; returning and switching apps before the next check credits the old app from the latest input. Exclusive full-screen games and presentation mode never go idle; `QUNS_BUSY` (any full-screen app) only until 2x the threshold.
* Sleep/resume, lock/unlock, console/remote disconnect through the engine's hidden window (`WM_POWERBROADCAST` plus `RegisterSuspendResumeNotification`, `WM_WTSSESSION_CHANGE`); suspend/resume handled once per sleep; suspend budget 800 ms tracker + 800 ms writer. A shell/secure-desktop end is held 2 s and becomes `lock` if the lock follows. End reasons `sleep`, `lock`, `user_switch`, `idle`, `exited`, `superseded`, `user_edit`.
* Live exclusion (`subjects.excluded`): open spans end with `user_edit`, nothing new is recorded; re-including starts from that moment.
* IPC protocol 3: `set_subject_excluded`, `get_settings`, `set_settings` (see `crates/ipc/src/protocol.rs` header and ADR 0003). `engine_ctl` gained `exclude <id>`, `include <id>`, `settings`, `set-idle <secs>`. `Config::update_file` writes settings atomically, keeping unknown keys. `WriterHandle::client()` gives a cloneable job/close handle; `queries::application_subjects` loads the tracker's start-up state.
* Engine: `EngineOptions`/`start_with_listener` take `EngineSettings { app_tracking, tracking }` (tests use `EngineSettings::without_tracking()`); `Engine::system_event_handler()` is installed on the session-end watcher by `main`.

### Feature 6: Game tracking incl. Game Lobby integration (backend)

See [adr/0004-game-tracking.md](adr/0004-game-tracking.md). The dashboard UI is pending (developer, against IPC protocol 4).

* One game source chosen by the user: `[games] source = "engine" | "gamelobby"` (default `engine`), switchable live (`set_games_settings`); data of the other mode is kept. `[games] extra_game_folders` adds library folders.
* Own detection (engine mode, `crates/engine/src/apps/games.rs` + tracker): no store scanning; candidates only on exclusive D3D full screen in front or an executable under a game library folder; launchers, media players, browsers and helpers are never asked; each executable asked at most once. Pending candidates record provisional `game_session` spans under an excluded `exe:<exe>` game subject. Answers: game named X / not a game (hidden by corrections) / same as game Y (linked, re-attributed by corrections). `mark_as_game` / `unmark_game`. Toast "New game detected: <exe> — open 2LogIt to confirm" (WinRT, per-user AUMID `2LogIt`, `2logit:games` URI opening the dashboard; one per candidate, max 3/hour).
* `game_session` = process lifetime of the game's executables (all aggregate); active play = their `app_foreground`; idle never applies while a known game or pending candidate is in front (Feature 3 tracker changed).
* Views: `list_games` (per game: union total, active, sessions, first/last played, sources, executables) and `games_daily` (one row per game per local day, split at local midnight, union across sources). Storage keeps every session exactly.
* Game Lobby import (`crates/engine/src/games/gamelobby.rs`, source `gamelobby`): never writes Game Lobby's files. SQLite touches them only while Game Lobby runs (read-only, `NO_CKPT_ON_CLOSE`); closed without sidecars -> in-memory copy (max 64 MB, never a live fallback); closed with leftover `-wal`/`-shm` -> private copy under `<data>\tmp\gamelobby`. Only `games(id,title)` and `play_sessions(id,gameId,startedAt,endedAt,edited,interrupted)`, schema check before every sync, store-qualified keys, `external_id = id:startedAt:endedAt`, mirror of edits/deletes tracked in `import_hidden` (user corrections never overwritten), mass-change / replaced-database guard (fingerprint survives editing the oldest session) with `gamelobby_accept_changes`, one writer transaction per sync, idempotent; triggers: start, `ReadDirectoryChangesW` on `library.sqlite` / `-wal` only (10 s debounce), `gamelobby_sync_now` (max one sync per 5 s); retry with backoff.
* Storage: migration 0003 (`game_executables`, `game_candidates`, generic `sync_state`); `twologit_storage::{games, game_queries, imports}`; `edits::set_span_correction_on` / `set_span_excluded_on` for corrections inside a caller's transaction.
* IPC protocol 4 (documented in `crates/ipc/src/protocol.rs`): `list_game_candidates`, `answer_game_candidate`, `mark_as_game`, `unmark_game`, `list_games`, `games_daily`, `get_games_settings`, `set_games_settings`, `gamelobby_status`, `gamelobby_sync_now`, `gamelobby_accept_changes`; error code `conflict`. `engine_ctl` gained `candidates`, `answer`, `mark-game`, `unmark-game`, `games`, `games-daily`, `games-settings`, `set-game-source`, `gl-status`, `gl-sync`, `gl-accept`.
* Engine: `EngineSettings` gained `games`, `gamelobby_db` (`GameLobbyDb::Default | Path | Disabled`; `without_tracking()` disables it) and `notifications`. `clock::tz_offset_at` gives historic UTC offsets for imports.

## Pending features

2. Core activity data model: dashboard inspection UI (developer, against IPC protocol 2)
3. Windows application tracking: dashboard UI (exclusion toggle, idle threshold setting) against IPC protocol 3
4. Custom tracking configuration
5. Website tracking
6. Game tracking: dashboard UI (candidates, games list, daily view, game source and Game Lobby status) against IPC protocol 4
7. Windows media tracking
8. External service integrations
9. Cross-device sync
10. Activity processing and session accuracy
11. Local history and basic inspection
12. Reliability and performance validation

## Architectural decisions

* Stack: Rust engine, Tauri dashboard, SQLite, named-pipe IPC. See [adr/0001-stack.md](adr/0001-stack.md).
* The engine is the only process that opens the database; the dashboard only talks IPC.
* The engine runs a current-thread tokio runtime for IPC (no worker threads, no timers while idle) plus two dedicated threads: the database writer and the database reader. Both block in `recv()` while idle; the writer wakes every 60 s only while at least one span is open, the reader once, 60 s after the last query, to close its connection.
* Activity data model (Feature 2, [ADR 0002](adr/0002-activity-data-model.md)): subjects identified by `(kind, canonical_key)`; one span = one continuous stretch of one activity kind on one subject/device/source; totals only within one kind; background runtime derived (union of `app_running` minus union of `app_foreground` per subject and device), never stored; no stored durations.
* Timestamps in the activity tables are UTC epoch milliseconds plus the local UTC offset in minutes at start and end (read from Windows, DST-aware, on demand).
* Database integrity: enum `CHECK`s mirror the Rust enums, end >= start, open <=> no end; one open span per (subject, kind, device, source) (partial unique index); imports idempotent per `(source_id, external_id)`; observed span columns immutable (triggers), the end written once.
* Corrections are stored beside the original (`span_corrections`, one row per span) with an append-only `correction_history`; `activity_effective` applies them and flags spans excluded by a correction or by their subject. Only finished spans can be corrected.
* Privacy enforced in code: application keys are executable names, website keys host names, no key or name may look like a URL, query string or path; provider metadata only from an allow-list of typed, length-limited keys (4 KiB max), validated on every path into the database. Storage cannot tell a window title from a product name: providers must pass product names and should use `SubjectRef::application` / `SubjectRef::website`.
* Single writer: one thread owns the read-write connection; providers emit through the `EventSink` into a channel; batches commit after 1 s or 256 events in one transaction, one savepoint per event (a bad event is logged and skipped); failed commits are retried, never silently dropped. Crash recovery at start-up closes `open` spans at `last_seen` (status `recovered`, end reason `crash_recovered`). Shutdown order: providers stop -> reader closes -> writer drains, closes open spans (`shutdown`), commits and closes the database -> pipe released. `WriterHandle::close_all_open(at, tz, reason)` is the hook for sleep handling.
* IPC reads use a separate read-only connection on the reader thread (WAL: readers and the writer never block each other; slow queries never delay ingestion; no SQLite I/O on the IPC thread). Opened on first query, closed after 60 s idle. Multi-statement queries run in one read transaction (one snapshot); abandoned queries are skipped when queued and interrupted when running.
* IPC protocol 2: data records are defined once in `twologit_core::query` (re-exported as `twologit_ipc::model`); any change there is a protocol change. Pages are limited to 500 items; a response larger than the 1 MiB frame becomes a `response_too_large` error; data queries time out after 10 s (`unavailable`).
* The local device row is created from `app_meta.device_id` and named "This PC"; the computer name is not stored.
* Per-user pipe `\\.\pipe\2LogIt.engine.<user SID>`; DACL grants the current user and SYSTEM only; `PIPE_REJECT_REMOTE_CLIENTS`. The name is predictable and machine-wide, so another local user can create it first: the engine's first instance uses `FILE_FLAG_FIRST_PIPE_INSTANCE` (it never joins a foreign pipe, it refuses to start), and the client verifies before sending anything that the server process's token user equals the current user (`GetNamedPipeServerProcessId` -> `OpenProcess` -> `OpenProcessToken` -> `TokenUser` -> `EqualSid`), failing closed with `UntrustedServer`.
* IPC framing: `u32` LE length + JSON, max 1 MiB, `Hello` handshake with `protocol_version` (currently 1) checked on both sides; a mismatch error carries `supported_version`. The server closes connections idle for 60 s and frames stalled for 5 s.
* Single instance per user via named mutex `Global\2LogIt.Engine.<user SID>` (no privilege needed; verified as a non-elevated user). If that name is inaccessible the engine falls back to `Local\2LogIt.Engine.<user SID>`.
* Start-up order: instance lock -> claim pipe (first instance) -> config -> logging -> database -> serve. A second engine therefore stops before touching config or the database.
* Logoff / OS shutdown: a hidden top-level window on a dedicated thread (blocked in `GetMessageW`, no idle CPU) answers `WM_QUERYENDSESSION` with TRUE and holds `WM_ENDSESSION` (at most 4.5 s) until the engine has shut down and flushed its log. `SetProcessShutdownParameters(0x280, SHUTDOWN_NORETRY)`.
* Migrations are embedded SQL files, one `BEGIN IMMEDIATE` transaction each with `user_version` re-read inside it (already-applied migrations are skipped), tracked by `PRAGMA user_version`; a database newer than the build is refused. Migration SQL must not contain `BEGIN`/`COMMIT`; migrations that rebuild tables set `disable_foreign_keys` (FKs off around the transaction, `PRAGMA foreign_key_check` before commit).
* `TWOLOGIT_HOME=<root>` relocates all state to `<root>\data` and `<root>\config` (tests, dev).
* Config problems never block start-up: an invalid file is renamed `config.toml.invalid-<unix-millis>[-n]` (never overwriting an earlier backup) and defaults are used; if it cannot be renamed it is left untouched; failing to write defaults is only a warning.
* Timestamps in `app_meta` are Unix seconds, config backup names Unix milliseconds (no date/time dependency yet).
* Logs never contain personal content (titles, URLs, paths of user files). Logged paths have the user profile replaced by `%USERPROFILE%`; release builds log a panic's location but not its message.
* Autostart (`crates/dashboard/src/autostart.rs`): registry logic is parameterized by a `Keys` set, tests use a throwaway `HKCU\Software\2LogIt-test-<pid>-<nanos>-<n>` tree and never the real Run key. Stored command is compared case-insensitively with the expected one; a difference means `stale` (Fix rewrites it). `StartupApproved\Run\2LogIt` (12 bytes) is honoured: first byte `03`/`07` = disabled by the user (reported as `disabled_by_windows`, never overridden by the first-launch default or Fix); `02`/`06` or absent = enabled. This byte meaning is observed Windows behaviour, not documented (checked against other entries on the dev machine). Only an explicit "on" in our Settings view writes `02` + 11 zero bytes over a disabled entry. If the engine exe is missing at first launch nothing is written and the marker stays unset, so a later launch retries.
* Engine start from the dashboard: `CreateProcessW` with `CREATE_NO_WINDOW | DETACHED_PROCESS`, no inherited handles, working directory = engine directory (environment is inherited, so `TWOLOGIT_HOME` carries over); the engine is only launched if no engine already answers; then `engine_status` is polled every 150 ms for up to 3 s. Stop uses IPC `Shutdown`, then waits up to 5 s for the pipe to disappear.
* Dashboard: new commands `autostart_status`, `set_autostart`, `fix_autostart_path`, `start_engine`, `stop_engine`, each in the build.rs manifest with its own `allow-*` permission in the capability.
* Dashboard: CSP adds `object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'`; only `engine_status` is in the app ACL manifest and the main window's capability grants exactly `allow-engine-status`.
* Feature 3 ([ADR 0003](adr/0003-windows-app-tracking.md)): application identity = lowercase exe file name (UWP: AUMID); names from the version resource; no paths/titles/command lines are read or stored. Known apps = persisted `application` subjects (hybrid rule). `app_running` starts are never before the app's previous local `app_running` end or the last resume (no double counting across restarts/sleep). Exclusion closes with `user_edit`. Write requests run on the writer and notify the tracker inside the writer job. Settings writes keep unknown config keys and never overwrite an invalid file.
* Engine threads with app tracking: IPC runtime, writer, reader, `2logit-apps` (hooks, blocked in `MsgWaitForMultipleObjectsEx`), session-end window, plus thread-pool exit waits.
* Feature 6 ([ADR 0004](adr/0004-game-tracking.md)): exactly one game source (`engine` or `gamelobby`); engine-found games are `game` subjects `exe:<exe>` linked through `game_executables`; candidates are asked once, recorded provisionally under an excluded subject; answers and imports change observed spans only through corrections; daily/summary views merge overlapping game time across sources at read time. Game Lobby is read strictly read-only on the importer thread; mass changes are held for the user. New threads: `2logit-gamelobby` (blocked), `2logit-notify` (after the first toast).

## Known issues

* Failures before the configured logger is up are logged by a minimal early logger (level info, no retention pruning) in the same log directory; only a failure to resolve the app paths themselves is limited to stderr, which does not exist in release builds.
* Durability: SQLite runs `journal_mode=WAL` with `synchronous=NORMAL`. This never corrupts the database, but on power loss or an OS crash the last committed transaction(s) may be lost. Accepted for activity data. If WAL cannot be enabled the engine logs a warning and continues.
* The pipe name is in a machine-wide namespace: another local user can pre-create it and keep our engine from starting (denial of service only; the client refuses to talk to a foreign pipe server). A pre-created `Global\` mutex no longer blocks start-up: if no verified engine answers on the pipe, the engine takes the `Local\` lock and lets the pipe claim decide.
* Client trust check: the pipe must be owned by the current user (the server sets `O:<user SID>`) and labelled at least Medium integrity (`S:(ML;;NW;;;ME)`); where the server process token is readable it must also be the current user at Medium or above. If the token is not readable (access denied, e.g. a non-elevated client and an elevated engine) the owner and label checks alone decide. The elevated-engine case has not been tested manually yet.
* Residual: an administrator or SYSTEM (anyone with `SeRestorePrivilege`/`SeRelabelPrivilege`) can forge a pipe with our owner and label; that is outside the threat model, since such a principal controls the machine anyway. A same-user process at Medium integrity or above is fully trusted, by design.
* Residual: a connection whose response write is abandoned after the 5 s write deadline is forcibly disconnected (`DisconnectNamedPipe`), because dropping a tokio pipe does not cancel pending writes. Connections cut off by the 2 s drain at server stop are dropped without that, so their pipe instances may linger until the engine process exits.
* Minor IPC hardening left from the third review (none exploitable by another user): disconnect (not just drop) pipe instances on idle/stall/oversize/I-O-error endings so a non-reading same-user client cannot leave kernel instances behind; map ACCESS_DENIED on client open to `UntrustedServer` (better diagnostics); retry the pipe bind once when the old engine disappears mid-check during a restart; tighten the label-ACE size check; refuse restricted / AppContainer server tokens; a real Low-IL test (the reviewer's probe confirmed Low-IL squatters are refused, but it is not in the repo).
* Elevated-engine paths (owner set while elevated, token ACCESS_DENIED fallback) are reasoned, not run.
* Activity queries filter on the `activity_effective` view, whose effective times are `coalesce` expressions, so time-range filters scan instead of using the time indexes. Fine at inspection volumes; revisit (materialised effective range) in Feature 11 if large histories get slow.
* Totals sum spans of the same kind and subject from different sources without de-duplicating overlaps (background runtime does use unions). Overlap merging belongs to Feature 10.
* If the machine sleeps with spans open and nothing closes them, the next 60 s checkpoint extends them over the sleep. Feature 3 closes all spans on `PBT_APMSUSPEND`; if Windows does not deliver it (critical suspend, some Modern Standby transitions), spans can still be extended over the sleep. On Modern Standby the screen-off lock ends foreground time, but `app_running` continues through standby.
* Feature 3 limitations: UWP apps are detected only when in front (their AUMID key cannot be matched by the exe-name snapshot). Hidden starts of known apps are found up to 60 s late (the start time is still exact). Processes that cannot be opened (protected, other users) are not tracked. Apps sharing an executable file name share a subject. Backdated starts use the current UTC offset. A window that stays invisible for more than 3 s after activation is not counted until the next foreground event. Foreground time in a non-full-screen video player stops after the idle threshold (media is Feature 7). Very short foreground spans from rapid switching are kept (merging is Feature 10). The sleep/resume and lock/unlock paths are covered by unit tests and a message-level test of the hidden window, not by a real suspend or lock of the dev machine. Exit codes are not recorded (no metadata key).
* Settings writes lose comments in `config.toml` (the `toml` crate does not preserve them).
* Feature 3 review follow-ups (2026-11-26): `RegisterSuspendResumeNotification` is unverified on real Modern Standby hardware. The idle-return backfill credits from the latest input Windows reports at the switch, which is often the switching input itself (a lower bound). Foreground ends caused by the shell / secure desktop / an invisible window reach the database up to 2 s later (held for the lock grace period). A failed `UnregisterWaitEx` leaks that wait's context and handle (logged). If the wall clock is more than 30 s behind an app's previous running end, its running span is postponed until the clock catches up (no overlap, time before that is not recorded).
* Crash-recovered spans take the start's UTC offset as their end offset (the offset at the crash is unknown).
* The privacy checks on names are heuristics (URL and path patterns). A provider could still pass, e.g., a window title as an application's detected name; Feature 3 must use product names, not window titles.
* `seed_demo` must only run while the engine is stopped (single-writer rule); it does not check.
* Device id change (review nit 14): if `app_meta.device_id` changes (restored backup, manual edit), opening demotes the previous local device to a remote one and creates the new local device; spans keep their original device. There is no merge of the two devices yet.
* Repeated name updates (review nit 15): if a provider alternates between two detected names for the same subject, every change rewrites `detected_name` and `updated_utc_ms`. Harmless but noisy; a debounce or "most frequent name" rule can come with Feature 3.
* Strict wire enums (review nit 16): IPC enums (kinds, statuses, end reasons, device kinds, metrics) deserialize strictly, so a newer engine sending a new variant breaks an older client's parsing of that response. Adding a variant therefore requires a protocol version bump (as does any change to `twologit_core::query`); an `unknown` fallback variant could relax this later.
* Subject merge cost (review nit 17): merging two subjects (e.g. a renamed executable) is only possible today by correcting every span's subject; there is no subject-level alias/merge. Deferred to Feature 10/11.
* Enum values are guarded by `CHECK` lists; adding one later needs a table rebuild migration (see ADR 0002).
* Autostart: the Run entry points at the location of the dashboard/engine that was launched first (a dev build under `target\` if that is what is run) until an installer exists; use Settings > Fix after moving the files. Running a dev dashboard on a machine registers that build at sign-in.
* No tray icon: after sign-in the engine is invisible; the only UI is opening the dashboard (deferred suggestion).
* Not exercised by clicking (no click automation): the switch, Fix, Start/Stop buttons and the stop confirmation in the page. Their backend logic is covered by tests; the Settings view was only captured as a screenshot (engine stopped and running).
* Registry tests rely on HKCU being writable; a test that panics before its drop guard could leave a `Software\2LogIt-test-*` key behind (harmless).
* Placeholder app icon.
* The dashboard capability grants no plugin or core permissions (only the app's own commands); revisit when the UI needs events or windowing APIs.
* Feature 6 limitations: borderless-window games are found only through the game-folder signal (they report `QUNS_BUSY`); a Game Lobby game and an engine-found game are separate subjects unless the user answers "same as" (only then are their sessions merged); the toast's `2logit:` URI points at the dashboard next to the running engine (a dev build if that is what runs, like autostart) and the dashboard does not handle the `2logit:games` argument yet (UI work), nor a second instance; after the first toast the WinRT libraries stay loaded (working set ~16.5 -> ~25.7 MB); the toast itself was not checked visually (its `Show()` succeeded per the log). Game Lobby: sessions whose game id fails the privacy check get a hashed key; a session crossing a DST change uses its start offset for the day split; when Game Lobby is closed the database is read from an in-memory copy (bounded to 256 MB, else a normal read-only open). The Game Lobby watch is only set up while the import is on and its folder exists; if Game Lobby is installed later, the next sync request or engine start picks it up. `games_daily` is limited to 400 days per request. Also documented, not fixed: sessions are not merged after the fact (only at read time; Feature 10); the local-day split uses each span's start offset, so a session crossing a DST change is split in that offset; uninstalling will need to remove `HKCU\Software\Classes\AppUserModelId\2LogIt` and `HKCU\Software\Classes\2logit` (no installer yet); the `2logit:` URI can be invoked by any web page or program (it only opens the dashboard; the dashboard must parse its argument strictly, e.g. `spans:<id>`, and never act on it beyond navigation).

## Tests performed

Feature 1 (2026-11-22):
* `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`: clean.
* `cargo test --workspace`: 79 passed, 0 failed (core 18, engine 11 + 2 e2e, ipc 23 + 13 integration, storage 12).
* Manual: release engine start, `engine_ctl status/ping/shutdown`, second instance exits 0 with a log line, squatted pipe refused (exit 1, no config/DB created), `WM_ENDSESSION` on the real binary triggers graceful shutdown, dashboard shows live engine status.
* Three independent security reviews of IPC/storage/engine; findings fixed except those listed under Known issues. A runtime probe created pipes from a Low-integrity token with 11 descriptor variants: all were refused by the client or could not be created.

Feature 2 (2026-11-23):
* `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`: clean.
* `cargo test --workspace`: 128 passed, 0 failed (core 30, engine 13 + 3 e2e, ipc 24 + 3 data + 13 roundtrip, storage 14 + 28 activity), after the fixes from an independent review (environment errors keep the batch, no per-event retry, wider enum lists, query cancellation, streaming background runtime, wider privacy heuristics, typed constructors, panic isolation, time clamping, parent-cycle guard, read snapshots, device-id demotion). The disk-full regression test was confirmed to fail without its fix.
* Manual (release, `TWOLOGIT_HOME` temp dir): `seed_demo` (25 events, 0 rejected), engine start, `engine_ctl status/db-info/devices/sources/categories/subjects/spans/span/totals` return the seeded data (unknown span -> `not_found`, exit 1), `engine_ctl shutdown` -> exit code 0, WAL checkpointed on close.
* Upgrade: a real schema-v1 database left by Feature 1 test runs was opened by the new release engine: migrated to v2, device id preserved as the local device "This PC".
* Dashboard: every view rendered against seeded data and checked from window captures (Overview, Totals, Spans + detail of a corrected span, Subjects, Devices, Sources, Categories, engine-not-running state). Not exercised (no click automation): filter changes, pagination, custom range, search box, include-excluded toggle.

Engine autostart and dashboard controls (2026-11-23):
* `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`: clean. `cargo test --workspace`: all passed (engine 13 + 5 new flag-parsing tests, dashboard 19 new: autostart 13, engine process 6 of which 1 ignored). The ignored `engine_start_stop_cycle` (real engine start, already-running start, stop, stop when not running) was run manually with `TWOLOGIT_HOME` set and passed. `cargo build --release -p twologit-engine -p twologit-dashboard` OK.
* Manual (release): with no `2LogIt` value present, launching the dashboard created the Run value `"...\target\release\2logit-engine.exe" --autostart` and the marker; Settings view captured with the engine stopped and running; the exact Run command line started the engine and the log shows "started at Windows sign-in (--autostart)"; `--bogus` is logged as ignored and the engine still runs; `engine_ctl shutdown` stopped it. The registry was restored afterwards (Run value and `HKCU\Software\2LogIt` removed).

Feature 3 (2026-11-26):
* `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`: clean. `cargo test --workspace`: all passed (new: 19 tracker tests with a fake OS, 3 Win32 layer tests, IPC write-request wire format, e2e exclusion + settings over IPC, `application_subjects`, config `update_file` and idle validation, hidden-window power/session dispatch). The ignored real integration test (`apps::tests::real_app_is_tracked_from_start_to_exit`: starts charmap.exe, focuses it from a helper process, closes it) was run manually and passed; it found that apps can be activated before they are visible, which led to the 250 ms re-check.
* Manual (release, `TWOLOGIT_HOME` = temp dir, confirmed by the log's config path and an unchanged real `%LOCALAPPDATA%\2LogIt`): charmap and winver opened, switched 6 times, winver closed, charmap killed: correct `app_running` (creation -> exit) and `app_foreground` spans; hidden charmap start found by the snapshot with its exact creation time; `exclude 2` closed its span with `user_edit`, `include 2` restarted at that moment; `set-idle 120` persisted (`config.toml`) and survived a restart, `set-idle 10` -> `bad_request`; restart loaded known=3; shutdown closed 2 open spans (`shutdown`), 243 events, 0 rejected.

Feature 3 review fixes (2026-11-26): 14 findings of an independent review fixed (open running span left open when a re-scan found only unwatchable processes; `QUNS_BUSY` limited to 2x the idle threshold; `RegisterSuspendResumeNotification` with an idempotent suspend/resume; leak instead of free on `UnregisterWaitEx` failure; long image paths; CoreWindow preferred for UWP; thread-id reuse race on stop; settings writer without holding the settings lock during file I/O, one thread; start never before the previous end with a clock behind; pending window of the same app keeps the span; lock reason for a shell end just before the lock; rate-limited look-ups for unwatchable apps; idle return + switch credits the old app; suspend within ~2 s).
* `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`: clean. `cargo test --workspace`: all passed (engine lib 45 + 2 ignored, e2e 5; new tracker tests for the unwatchable re-scan, which was confirmed to fail without the fix, busy full screen, clock behind, lock after a shell end, idle return + switch; e2e test that a duplicate suspend closes nothing new and the next sleep after a resume is handled). Real charmap test (`--ignored`) passed: running 1795725273322 -> 1795725275115 (`exited`), foreground 1795725273810 -> 1795725275096 (`superseded`).
* Release re-measurement with `TWOLOGIT_HOME` = temp dir (confirmed in the log, real `%LOCALAPPDATA%\2LogIt` unchanged): see the table below.
* Final coordinator check (release, temp `TWOLOGIT_HOME`, 90 s with real use): Notepad, Character Map, Discord and Claude recorded with running, foreground and derived background totals; Character Map closed after 4 s gave running 4.0 s / foreground 3.5 s. The database contained no `\Users\` path and no username. Engine exit code 0.

Feature 6 backend (2026-11-27):
* `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`: clean. `cargo test --workspace`: all passed (engine lib 76 + 3 ignored, engine e2e 5 + games e2e 1, storage 16 + 29 + 10 new game tests, ipc 26 + 3 + 13, core 34, dashboard 18 + 1 ignored). New: 11 tracker game tests with a fake OS (full-screen and game-folder candidates, asked once, launchers/helpers/rejected never asked, presentation mode no signal, idle suppression while a game is in front, process-lifetime aggregation of several executables, sleep/resume, answers game / not game / same as, mark/unmark live, mode switching live) plus 2 detection-rule tests (launcher/helper lists, game folders), 15 Game Lobby tests against temporary databases built from the real tables' CREATE statements (schema ok / extra columns / missing column / missing table / newer `user_version` / not a database / missing file, open sessions skipped then imported, invalid rows, edited -> new span + old hidden, delete -> hidden and restore -> shown, idempotent re-sync, mass-deletion guard + accept, empty and replaced database guard, busy database (2 s timeout) never written, no file or sidecar created by reading, identities without paths, importer thread: start/switch/folder change/off/schema mismatch, folder watch filter), 10 storage game tests (candidate hidden, answers incl. re-attribution with originals kept, conflict/invalid/not found, mark/unmark, daily split at local midnight, union across sources, active play, crash reconcile, sync state), protocol wire forms, toast XML and rate limit, historic UTC offsets.
* Real Game Lobby database, read-only dry run (`games::gamelobby::tests::real_gamelobby_dry_run`, `--ignored`): `user_version` 1, schema matches, 23 finished sessions of 4 games, 0 open, 0 invalid, read in ~2 ms; `library.sqlite`, `-wal` and `-shm` size and mtime unchanged.
* Manual (release, `TWOLOGIT_HOME` = temp dir, confirmed by the log location; real `%LOCALAPPDATA%\2LogIt` unchanged since 2026-11-23): (a) `[games] source = "gamelobby"`: the engine imported the real 23 sessions at start (8 ms, read 2 ms); `engine_ctl gl-status` / `games` (TEKKEN 8, Soundpad, Zelda: Ocarina of Time with 20 sessions, Silver Pines) / `games-daily 60` correct; `gl-sync` again: 0 inserted, 2 ms (36 ms IPC round trip). (b) `set-game-source engine` live, then Character Map started from a temp `...\steamapps\common\Char Quest\` folder: candidate 1 (`game_folder`, suggestion "Character Map"), provisional session hidden from `games`, toast shown (`Show()` succeeded; not checked visually), `answer 1 game Char Quest` -> confirmed, the game counted with its provisional time and the `game_session` matched the process lifetime exactly (`exited`); daily row shown. The registry keys created by the toast (`HKCU\Software\Classes\AppUserModelId\2LogIt`, `HKCU\Software\Classes\2logit`) did not exist before and were deleted afterwards. Game Lobby's files were unchanged after the runs.

Feature 6 review fixes (2026-11-27): an independent review found 6 issues plus nits, all fixed:
* (critical) with Game Lobby closed but `-wal`/`-shm` left behind, the importer opened Game Lobby's files: SQLite wrote `-shm` on every read, the watch followed it, and the close tried a checkpoint under an exclusive lock. Now: the watch ignores `-shm`; live reads only while Game Lobby runs, with `NO_CKPT_ON_CLOSE`; otherwise private copies; no live fallback when no sidecars exist. Regression test hashes all three files (it fails when the live path is used, checked);
* the replaced-database guard tripped on an edited oldest session (fingerprint now `v2:` with the gameId hash, ignoring a start change marked `edited`);
* `games_daily` range overflow (`checked_sub`, times bounded to 1970..3000) and the reader thread survives a panicking query (`catch_unwind` -> `internal`);
* full-screen candidates after Alt+Tab (now confirmed by a second check 5 s later with the same app in front);
* mirror state lived in the correction note (now `import_hidden`; user exclusions and notes survive hide/unhide);
* a failed `create_candidate` could make provisional time count (new `exe:` subjects are created excluded; unlinked `exe:` games never count);
* nits: only read columns required; 64 MB copy cap; unmark after "same as" stops re-attribution; no "same as" to an excluded game; `gamelobby_sync_now` rate-limited (5 s); populated v2 -> v3 upgrade test; helper names matched as whole words (`crashbandicoot.exe` is asked about).
* `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`: clean. `cargo test --workspace`: all passed (engine lib 84 + 3 ignored, engine e2e 5 + games e2e 1, storage 16 + 29 + 14, ipc 26 + 3 + 13, core 34; dashboard tests also passed while another developer was changing that crate). `cargo build --release -p twologit-engine` OK.
* Real Game Lobby dry run again (Game Lobby running, live read-only path): 24 finished sessions of 5 games, 0 open, 0 invalid, read in ~11 ms incl. the process check; `library.sqlite`, `-wal`, `-shm` size and mtime unchanged.

## Performance measurements

Feature 1, release build, Windows 11, 16 logical cores, engine idle with no providers (2026-11-22):

| Metric | Result |
| --- | --- |
| Engine CPU time over 120 s idle | 0 ms (0%) |
| Engine working set / private bytes | 13.5 MB / 5.6 MB |
| Engine threads | 5 |
| Engine start to IPC-ready | 63–119 ms (first run, incl. DB creation); 20 ms warm |
| Engine exe size | 2.15 MB |
| Fresh database size | 8 KB |
| Dashboard (release) main process working set | ~31 MB (plus WebView2 child processes, only while open) |

Feature 2, release build, same machine, engine idle with no providers and no open spans (2026-11-23):

| Metric | Result |
| --- | --- |
| Engine CPU time over 60 s idle (before any query) | 0 ms (0%) |
| Engine CPU time over 60 s idle (after queries, reader connection closed) | 0 ms (0%) |
| Engine working set / private bytes, idle | 13.8 MB / 5.8 MB |
| Engine working set / private bytes, right after 9 dashboard-style queries | 14.2 MB / 6.0 MB (back to 14.0 / 5.8 after the reader closed) |
| Engine threads | 5-8 (incl. writer and reader; the rest are Windows/tokio pool threads that come and go) |
| Engine start to IPC-ready (measured by polling with `engine_ctl ping`) | ~150 ms, existing database |
| Engine exe size | 2.80 MB (after the review fixes) |
| Re-measured after the review fixes: CPU over 60 s idle / working set / private bytes | 0 ms / 13.7 MB / 5.8 MB |
| Final build, after dashboard queries: CPU over 60 s idle / working set / private bytes | 0 ms / 13.9 MB / 5.9 MB |
| Dashboard main process working set (data browser) | ~27.5 MB, plus WebView2 children (~120 MB), only while open |
| Fresh database size (schema v2, seeds) | 148 KB (37 pages of 4 KB: one per table and index); the demo data still fits in it |

Feature 3, release build, same machine, app tracking on (2026-11-26):

| Metric | Result |
| --- | --- |
| CPU over 60 s, a foreground span open (Discord in front, user's session) | 0 ms |
| CPU over 60 s, taskbar focused (no foreground span; the user brought Discord back during the window) | 0 ms |
| CPU while driving apps for 56 s (2 launches, 6 switches, close, kill) | 15.6 ms (one scheduler tick) |
| CPU for 100 foreground switches in 21.6 s | 62.5 ms (~0.6 ms per switch) |
| Working set / private bytes | 17.1 / 6.3 MB idle; 17.7 / 7.0 MB after the switching run |
| Threads | 8-9 |
| Engine exe size | 2.94 MB |

Feature 3 after the review fixes, release build, same machine (2026-11-26):

| Metric | Result |
| --- | --- |
| CPU over 60 s, no foreground span open, 2 running spans, no span changes | 0 ms |
| CPU over 60 s right after start while the user was switching apps (not idle) | 31 ms |
| CPU for 100 foreground switches in 21.9 s | 125 ms (~1.3 ms per switch; 15.6 ms tick granularity) |
| Working set / private bytes | 16.3-16.6 / 6.6-7.1 MB idle; 16.8 / 7.3 MB after the switching run |
| Threads | 8 |
| Engine exe size | 2.97 MB |

Feature 6, release build, same machine (2026-11-27):

| Metric | Result |
| --- | --- |
| CPU over 60 s, game source `gamelobby` (import idle, watching Game Lobby's folder) | 0 ms |
| CPU over 60 s, game source `engine`, fresh engine | 15.6 ms (one scheduler tick) |
| Working set / private bytes, `gamelobby` mode | 17.0 / 6.7 MB, 9 threads |
| Working set / private bytes, `engine` mode before any toast | 16.5 / 6.5 MB, 9 threads |
| Working set / private bytes, `engine` mode after a toast (WinRT loaded) | 25.7 / 7.8 MB, 13 threads |
| Game Lobby sync, 23 sessions: first import / idempotent re-sync | 8 ms (read 2 ms) / 2 ms (read 1 ms) |
| Engine exe size | 3.79 MB (WinRT toast bindings, SQLite serialize) |

## Deferred suggestions

* Tray icon for the engine (status, open dashboard, pause), now that it runs invisibly from sign-in.
* Further IPC write requests (corrections, rename, categories, tags) can follow `set_subject_excluded`: `WriterClient::exec` plus `EngineApi::command`.
* Detect missed suspends (wall-clock jump vs. monotonic clock) and close spans at the jump.
* Debounce very short foreground spans (Alt+Tab) or leave it to Feature 10 merging.
* Subject alias/merge table so renamed executables or re-keyed media items can be merged without per-span corrections (review nit 17).
* Lenient IPC enum decoding (`unknown` fallback) so new kinds do not force a protocol bump (review nit 16).
* Effective-range index or materialised columns for `activity_effective` if history queries become slow (Feature 11).
* Installer / MSIX packaging and code signing.
* Feature 6: run toasts on a thread that exits (or in the dashboard) to give back the WinRT working set; offer "same as" suggestions between engine-found and Game Lobby games; single-instance handling of `2logit:games` in the dashboard.
