# ADR 0002: Activity data model, single writer and read API

Status: accepted (Feature 2)

## Context

Every later feature (application, website, game and media tracking, imports, sync, history views) records "something happened to something for some time". The model must keep totals honest (never add foreground time to background time), survive crashes without losing or duplicating data, keep personal content out of the database, and let the user correct data without destroying what was observed. The engine's budget stays at ~0% idle CPU and well under 40 MB.

## Decision

### Concepts

* **Subject**: the tracked thing, identified by `(kind, canonical_key)`: `application` (`code.exe`), `website` (host name), `game`, `music_track`, `music_album`, `artist`, `movie`, `tv_show`, `tv_episode`, `podcast`, `podcast_episode`, `audiobook`, `video`, `custom`. It has a detected name, an optional user rename, a category, an optional parent (episode -> show, track -> album), an `excluded` flag and free user metadata.
* **Activity span**: one continuous stretch of exactly **one** activity kind on one subject, device and source: `app_running`, `app_foreground`, `media_playback`, `game_session`, `web_active`, `web_open`, `custom`. Totals are only summed within one kind.
* **Background runtime is derived**, never stored: per (subject, device), the union of `app_running` spans minus its intersection with the union of `app_foreground` spans, clipped to the requested range (`queries::background_runtime`). Storing it would duplicate data that goes stale whenever a span is corrected.
* **Device**, **source** (`windows.apps`, `spotify`, `manual`, ...) and **category** (8 built-ins with stable keys; renamable and deletable, deletion un-categorises subjects).
* **Tags** on subjects and spans; `subject_links` for relations such as `performed_by`.

### Storage (migration 0002)

* All tables `STRICT`; timestamps are UTC epoch milliseconds, local offsets are minutes (`start_tz_offset_min`, `end_tz_offset_min`), so local-day views survive time zone and DST changes.
* Enum columns have `CHECK` lists mirroring the Rust enums (a test inserts every variant). Device kinds: `pc`, `phone`, `tablet`, `speaker`, `tv`, `console`, `car`, `web`, `unknown`. End reasons: `exited`, `crash_recovered`, `sleep`, `shutdown`, `idle`, `user_edit`, `superseded`, `imported`, `paused`, `stopped`, `lock`, `logoff`, `user_switch`. **Adding an enum value later requires a table rebuild** (SQLite cannot alter a `CHECK`): a migration with `disable_foreign_keys` that creates the new table, copies, drops and renames. This was chosen over lookup tables (`kinds(id, name)` with foreign keys) because the values are closed sets owned by code, every query would otherwise need joins or string lookups, and the lists were widened up front (before the first release) to cover the foreseeable trackers. Further checks: `end >= start`, `last_seen >= start`, open <=> no end / no end offset / no end reason, offsets within +-14 h, JSON columns `json_valid` and size-capped.
* **One open span** per (subject, kind, device, source): partial unique index `WHERE status = 'open'`.
* **Idempotent imports**: partial unique index on `(source_id, external_id)`; the insert uses `ON CONFLICT DO NOTHING`.
* No stored duration: it is `end - start` and would otherwise disagree with corrections.
* **Corrections never overwrite observations.** Observed columns are protected by triggers (immutable identity/start; the end is written once). The user's correction lives in `span_corrections` (one row per span), every change is appended to `correction_history` (before/after JSON), and the view `activity_effective` presents spans with corrections applied and an `excluded` flag (span correction OR subject excluded). Only finished spans can be corrected.
* The local device row is created on open from `app_meta.device_id` (so a v1 database keeps its id). It is named "This PC"; the computer name is not stored.

### Privacy

* `SubjectRef::validate`: application keys are executable names (no `\ / :`), website keys are lowercase host names; no key or name may contain control characters or look like a URL or path: `scheme://`, `mailto:x`, `data:x`, `host.tld/...`, query strings (`?k=`, `&k=`), `C:\`, `\\server`, `%VAR%\`, `~/`, `~\`, `/a/b`. Enforced by the writer for every subject, including parents. Providers should build references with the typed constructors `SubjectRef::application(exe_name, product_name)` and `SubjectRef::website(host)`.
* **Storage cannot tell a window title from a product name.** "Quarterly report.docx - Word" passes every check. The checks only catch URLs and paths; keeping titles out is the provider's job: providers must pass product names (version resource, store or media-session metadata), never window titles.
* Provider metadata is a typed `ProviderMetadata` with an allow-list of keys (`exe_name`, `app_id`, `publisher`, `product_version`, `domain`, `browser`, `platform`, `store_id`, `media_app`, `media_length_ms`, `track_number`, `season_number`, `episode_number`, `release_year`, `elevated`), each with a fixed type and length, the same URL/path heuristics, and a 4 KiB cap. There is no key for titles, URLs or file paths and no free-form key; JSON from anywhere is parsed through the same validation. The database additionally requires a JSON object of at most 4 KiB.

### Events and the single writer

* Providers emit `RegisterSource`, `SpanStarted` / `SpanHeartbeat` / `SpanEnded` (identified by a provider-chosen `SpanKey { source, local: u64 }`, so providers never see database ids) and `SpanImported` (complete spans with `external_id` and a device hint).
* One thread (`2logit-db-writer`) owns the read-write connection. Events arrive over an unbounded std channel and are applied in order, batched into one `BEGIN IMMEDIATE` transaction per batch (after 1 s or 256 events, on flush, before any command, on shutdown). Each event runs in its own savepoint: an invalid event (validation, conflict, unknown key, constraint) is rolled back, logged and counted, the rest of the batch commits. An **environment error** (SQLite `FULL`, `IOERR`, `BUSY`, `LOCKED`, `NOMEM`, `READONLY`, `CANTOPEN`, `CORRUPT`, `NOTADB`) is not the event's fault: it aborts the whole batch, which is kept. A failed commit keeps the batch, restores the handle map and retries after 5 s, not on every new event (bounded at 100 000 queued events; beyond that the oldest are discarded with an error log).
* Event times more than 60 s in the future (start, heartbeat, end, import) are clamped to now and logged. A subject parent link that would create a cycle is not made (logged). Panics in writer jobs and reply callbacks are caught; a job that panics inside its own transaction is rolled back. Jobs and replies run on the writer thread and must not call the blocking `WriterHandle` methods (deadlock). A checkpoint is skipped when the flush before it failed.
* **Checkpoint**: only while at least one span is open, every 60 s, `last_seen_utc_ms` of open spans is set to now. With nothing open, the writer blocks in `recv()` without a timeout.
* **Crash recovery** on start-up (before the thread starts): every `open` span becomes `recovered` / `crash_recovered`, ending at its `last_seen` (at most ~60 s lost). The end offset is taken from the start offset.
* **Shutdown**: providers stop -> reader closes -> the writer drains the channel, commits, closes all open spans with `shutdown`, and closes the database (WAL checkpoint) -> the pipe is released. `WriterHandle::close_all_open(at, tz, reason)` is the hook for sleep/lock handling (Features 3/10); `WriterHandle::exec` runs a job on the writer connection (future write requests).

### Reads

IPC queries run on a separate thread (`2logit-db-reader`) with its own read-only connection (`SQLITE_OPEN_READ_ONLY`, `query_only`, 1 MiB cache), opened on the first query and closed after 60 s without one. Each query that runs several statements (count + page, totals + background runtime, span + history) runs in one deferred read transaction, i.e. one WAL snapshot. When the caller gives up (the 10 s IPC query timeout, a disconnect, server stop), a still-queued query is skipped and a running one is interrupted (`sqlite3_interrupt`), so abandoned queries cannot build a backlog. Reasons: with WAL, readers and the writer never block each other, so a slow inspection query cannot delay ingestion or checkpoints (as routing reads through the writer would), and SQLite I/O never runs on the IPC runtime thread. The cost is one idle thread and, only while the dashboard is in use, one connection.

### IPC (protocol version 2)

Read-only, paginated requests (`limit` 1..=500, `offset`): `get_db_info`, `list_devices`, `list_sources`, `list_categories`, `list_subjects`, `list_spans`, `get_span`, `get_totals`. Records are defined once in `twologit_core::query` and re-exported as `twologit_ipc::model`. Spans carry both original and effective values. A response that would exceed the 1 MiB frame is replaced by a `response_too_large` error; queries time out after 10 s (`unavailable`). New error codes: `not_found`, `unavailable`, `response_too_large`, `internal`.

## Alternatives considered

* **Storing background runtime or durations**: rejected; derived values go stale on correction.
* **Overwriting spans on correction**: rejected; loses the observation and makes auditing impossible.
* **Free-form provider metadata JSON with a deny-list**: rejected; a deny-list cannot anticipate every field a provider might add. An allow-list fails closed.
* **Writer inside the IPC runtime (tokio, `spawn_blocking`)**: rejected; it would put SQLite I/O on the runtime or start a blocking pool, and a dedicated thread that blocks in `recv()` costs nothing while idle.
* **Reads through the writer thread**: simpler (one connection) but couples dashboard latency with ingestion; rejected for the reason above.
* **Bounded channel with back-pressure**: providers emit rarely and must never block on the database; the unbounded channel plus the pending cap is simpler. Revisit if an importer sends very large batches.

## Consequences

* Two more threads in the engine (both blocked while idle).
* `ListSpans` and totals query the `activity_effective` view, whose effective times are `coalesce` expressions, so range filters scan rather than use the time indexes. Fine for inspection volumes; Feature 11 may add a materialised effective-range index.
* Totals sum spans of the same kind and subject from different sources without de-duplicating overlaps (background runtime does use unions). Feature 10 (merging) addresses overlaps between sources.
* Spans with no length inside the requested range count nowhere (neither in the per-kind sums nor in background runtime), and metrics that sum to zero produce no row.
* Excluding a *foreground* span while its *running* span stays included turns that time into background runtime (the application was running and is no longer known to have been in front). To drop the time entirely, exclude the running span too.
* Changing any record in `twologit_core::query` is a protocol change.
