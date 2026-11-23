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

## Pending features

2. Core activity data model
3. Windows application tracking
4. Custom tracking configuration
5. Website tracking
6. Game tracking
7. Windows media tracking
8. External service integrations
9. Cross-device sync
10. Activity processing and session accuracy
11. Local history and basic inspection
12. Reliability and performance validation

## Architectural decisions

* Stack: Rust engine, Tauri dashboard, SQLite, named-pipe IPC. See [adr/0001-stack.md](adr/0001-stack.md).
* The engine is the only process that opens the database; the dashboard only talks IPC.
* The engine runs a current-thread tokio runtime: no worker threads, no timers, nothing scheduled while idle.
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
* Dashboard: CSP adds `object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'`; only `engine_status` is in the app ACL manifest and the main window's capability grants exactly `allow-engine-status`.

## Known issues

* Failures before the configured logger is up are logged by a minimal early logger (level info, no retention pruning) in the same log directory; only a failure to resolve the app paths themselves is limited to stderr, which does not exist in release builds.
* Durability: SQLite runs `journal_mode=WAL` with `synchronous=NORMAL`. This never corrupts the database, but on power loss or an OS crash the last committed transaction(s) may be lost. Accepted for activity data. If WAL cannot be enabled the engine logs a warning and continues.
* The pipe name is in a machine-wide namespace: another local user can pre-create it and keep our engine from starting (denial of service only; the client refuses to talk to a foreign pipe server). A pre-created `Global\` mutex no longer blocks start-up: if no verified engine answers on the pipe, the engine takes the `Local\` lock and lets the pipe claim decide.
* Client trust check: the pipe must be owned by the current user (the server sets `O:<user SID>`) and labelled at least Medium integrity (`S:(ML;;NW;;;ME)`); where the server process token is readable it must also be the current user at Medium or above. If the token is not readable (access denied, e.g. a non-elevated client and an elevated engine) the owner and label checks alone decide. The elevated-engine case has not been tested manually yet.
* Residual: an administrator or SYSTEM (anyone with `SeRestorePrivilege`/`SeRelabelPrivilege`) can forge a pipe with our owner and label; that is outside the threat model, since such a principal controls the machine anyway. A same-user process at Medium integrity or above is fully trusted, by design.
* Residual: a connection whose response write is abandoned after the 5 s write deadline is forcibly disconnected (`DisconnectNamedPipe`), because dropping a tokio pipe does not cancel pending writes. Connections cut off by the 2 s drain at server stop are dropped without that, so their pipe instances may linger until the engine process exits.
* Minor IPC hardening left from the third review (none exploitable by another user): disconnect (not just drop) pipe instances on idle/stall/oversize/I-O-error endings so a non-reading same-user client cannot leave kernel instances behind; map ACCESS_DENIED on client open to `UntrustedServer` (better diagnostics); retry the pipe bind once when the old engine disappears mid-check during a restart; tighten the label-ACE size check; refuse restricted / AppContainer server tokens; a real Low-IL test (the reviewer's probe confirmed Low-IL squatters are refused, but it is not in the repo).
* Elevated-engine paths (owner set while elevated, token ACCESS_DENIED fallback) are reasoned, not run.
* Placeholder app icon.
* The dashboard capability grants no permissions; revisit when the UI needs events or windowing APIs.

## Tests performed

Feature 1 (2026-11-22):
* `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`: clean.
* `cargo test --workspace`: 79 passed, 0 failed (core 18, engine 11 + 2 e2e, ipc 23 + 13 integration, storage 12).
* Manual: release engine start, `engine_ctl status/ping/shutdown`, second instance exits 0 with a log line, squatted pipe refused (exit 1, no config/DB created), `WM_ENDSESSION` on the real binary triggers graceful shutdown, dashboard shows live engine status.
* Three independent security reviews of IPC/storage/engine; findings fixed except those listed under Known issues. A runtime probe created pipes from a Low-integrity token with 11 descriptor variants: all were refused by the client or could not be created.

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

## Deferred suggestions

* Autostart of the engine at logon via the `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` key (no admin rights needed), with an on/off setting in the dashboard.
* Process-start detection strategy for Feature 3: compare event-driven options (WMI `Win32_ProcessStartTrace` needs elevation; ETW kernel process provider needs elevation; foreground-window WinEvent hook `EVENT_SYSTEM_FOREGROUND` needs none) against a low-frequency snapshot fallback, and pick the one with no polling at idle.
* Single-writer ingestion queue between providers and storage, with batching, once Feature 2 defines events: a dedicated DB writer thread owning the `rusqlite::Connection`, so SQLite I/O never runs on the IPC runtime thread.
* Installer / MSIX packaging and code signing.
