//! Feature 2 data model: schema, writer, corrections and queries against a
//! real SQLite file.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use rusqlite::{Connection, params};
use twologit_core::query::{
    ActivityDailyQuery, ActivityDailyView, SpanQuery, SubjectQuery, TotalMetric, TotalsGroupBy,
    TotalsQuery,
};
use twologit_core::{
    ActivityKind, Confidence, DeviceHint, DeviceKind, EndReason, ImportedSpan, MetaKey,
    ProviderEvent, ProviderMetadata, SourceId, SourceKind, SpanKey, SpanStart, SpanStatus,
    SubjectKind, SubjectRef, TrackingMethod,
};
use twologit_storage::edits::{self, SpanCorrection};
use twologit_storage::migrations::{self, MIGRATIONS};
use twologit_storage::queries;
use twologit_storage::{Clock, Database, ReadOnlyDatabase, WriterConfig, WriterHandle, spans};

// ------------------------------------------------------------------ helpers

struct FakeClock {
    now: AtomicI64,
    tz: i16,
}

impl FakeClock {
    fn new(now: i64, tz: i16) -> Arc<Self> {
        Arc::new(Self {
            now: AtomicI64::new(now),
            tz,
        })
    }
    fn set(&self, now: i64) {
        self.now.store(now, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
    fn tz_offset_min(&self) -> i16 {
        self.tz
    }
}

fn temp_db() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("2logit.db");
    (tmp, path)
}

/// Long flush window: nothing is committed until a flush or shutdown.
fn manual_config() -> WriterConfig {
    WriterConfig {
        flush_interval: Duration::from_secs(3600),
        max_batch: 10_000,
        checkpoint_interval: Duration::from_secs(3600),
        ..WriterConfig::default()
    }
}

fn start_writer(path: &Path, clock: Arc<FakeClock>, config: WriterConfig) -> WriterHandle {
    WriterHandle::start(Database::open(path).unwrap(), clock, config).unwrap()
}

fn src(id: &str) -> SourceId {
    SourceId::new(id).unwrap()
}

fn register(id: &str) -> ProviderEvent {
    ProviderEvent::RegisterSource {
        id: src(id),
        kind: SourceKind::LocalObserver,
        display_name: format!("Test {id}"),
    }
}

fn app(exe: &str) -> SubjectRef {
    SubjectRef::new(SubjectKind::Application, exe, exe.trim_end_matches(".exe"))
}

fn key(source: &str, n: u64) -> SpanKey {
    SpanKey::new(src(source), n)
}

fn started(
    source: &str,
    n: u64,
    subject: SubjectRef,
    kind: ActivityKind,
    at: i64,
) -> ProviderEvent {
    ProviderEvent::SpanStarted(SpanStart::observed(key(source, n), subject, kind, at, 60))
}

fn ended(source: &str, n: u64, at: i64) -> ProviderEvent {
    ProviderEvent::SpanEnded {
        key: key(source, n),
        at_ms: at,
        tz_offset_min: 120,
        reason: EndReason::Exited,
    }
}

fn imported(source: &str, external: &str, start: i64, end: i64) -> ProviderEvent {
    ProviderEvent::SpanImported(ImportedSpan {
        source: src(source),
        external_id: external.into(),
        subject: SubjectRef::new(SubjectKind::MusicTrack, "spotify:track:1", "Song").with_parent(
            SubjectRef::new(SubjectKind::MusicAlbum, "spotify:album:1", "Album"),
        ),
        kind: ActivityKind::MediaPlayback,
        start_ms: start,
        end_ms: end,
        start_tz_offset_min: -300,
        end_tz_offset_min: -240,
        tracking: TrackingMethod::ImportedExact,
        confidence: Confidence::Exact,
        device: DeviceHint::Other {
            id: "6f1c1a3e-0d5c-4b8e-9a0a-1f2e3d4c5b6a".into(),
            name: "Phone".into(),
            kind: DeviceKind::Phone,
        },
        metadata: None,
    })
}

fn read(path: &Path) -> ReadOnlyDatabase {
    ReadOnlyDatabase::open(path).unwrap()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn all_spans(path: &Path) -> Vec<twologit_core::query::SpanRecord> {
    let db = read(path);
    let q = SpanQuery {
        limit: 500,
        ..SpanQuery::default()
    };
    let mut items = queries::list_spans(db.connection(), &q).unwrap().items;
    items.sort_by_key(|s| s.id);
    items
}

// ------------------------------------------------------------------ schema

#[test]
fn migration_from_v1_preserves_device_id_and_adds_local_device() {
    let (_t, path) = temp_db();
    let device_id = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
    {
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(
            migrations::migrate_with(&mut conn, &MIGRATIONS[..1]).unwrap(),
            1
        );
        conn.execute(
            "INSERT INTO app_meta (key, value) VALUES ('device_id', ?1), ('created_at', '1')",
            [device_id],
        )
        .unwrap();
    }
    let db = Database::open(&path).unwrap();
    assert_eq!(db.schema_version(), migrations::latest_version());
    assert_eq!(db.app_meta().device_id().unwrap(), device_id);
    assert_eq!(db.device_id(), device_id);
    let devices = queries::list_devices(db.connection()).unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id, device_id);
    assert!(devices[0].is_local);
    assert_eq!(devices[0].kind, DeviceKind::Pc);
    // Reopening changes nothing.
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(queries::list_devices(db.connection()).unwrap(), devices);
}

#[test]
fn seeds_are_present() {
    let (_t, path) = temp_db();
    let db = Database::open(&path).unwrap();
    let sources = queries::list_sources(db.connection()).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].id, "manual");
    assert_eq!(sources[0].kind, SourceKind::Manual);
    let keys: Vec<_> = queries::list_categories(db.connection())
        .unwrap()
        .into_iter()
        .map(|c| (c.key.unwrap(), c.name, c.builtin))
        .collect();
    let expected = [
        ("productivity", "Productivity"),
        ("communication", "Communication"),
        ("browsing", "Browsing"),
        ("games", "Games"),
        ("music", "Music"),
        ("video", "Video"),
        ("system", "System"),
        ("other", "Other"),
    ];
    assert_eq!(keys.len(), expected.len());
    for ((k, n, b), (ek, en)) in keys.iter().zip(expected) {
        assert_eq!((k.as_str(), n.as_str(), *b), (ek, en, true));
    }
    let info = queries::db_info(db.connection(), db.path()).unwrap();
    assert_eq!(info.schema_version, migrations::latest_version());
    assert_eq!(info.device_id, db.device_id());
    assert!(info.db_file_bytes > 0);
    let rows = |t: &str| info.tables.iter().find(|c| c.table == t).unwrap().rows;
    assert_eq!(rows("categories"), 8);
    assert_eq!(rows("devices"), 1);
    assert_eq!(rows("activity_spans"), 0);
}

/// Inserts a span row with the given enum column values.
fn insert_raw(
    conn: &Connection,
    kind: &str,
    tracking: &str,
    confidence: &str,
    status: &str,
    end_reason: Option<&str>,
) -> rusqlite::Result<usize> {
    let device: String = conn
        .query_row("SELECT id FROM devices WHERE is_local = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO subjects (uuid, kind, canonical_key, detected_name, created_utc_ms, updated_utc_ms)
         VALUES ('00000000-0000-4000-8000-000000000001', 'application', 'a.exe', 'A', 0, 0)",
        [],
    )
    .unwrap();
    let (end, end_tz) = if status == "open" {
        (None, None)
    } else {
        (Some(20i64), Some(0i64))
    };
    conn.execute(
        "INSERT INTO activity_spans (uuid, subject_id, kind, device_id, source_id, start_utc_ms,
             end_utc_ms, last_seen_utc_ms, start_tz_offset_min, end_tz_offset_min, tracking_method,
             confidence, status, end_reason, created_utc_ms, updated_utc_ms)
         VALUES (lower(hex(randomblob(4))) || '-0000-4000-8000-' || lower(hex(randomblob(6))),
                 1, ?1, ?2, 'manual', 10, ?3, 10, 0, ?4, ?5, ?6, ?7, ?8, 0, 0)",
        params![
            kind, device, end, end_tz, tracking, confidence, status, end_reason
        ],
    )
}

#[test]
fn enum_checks_accept_every_rust_variant_and_reject_others() {
    let (_t, path) = temp_db();
    let db = Database::open(&path).unwrap();
    let c = db.connection();
    for kind in ActivityKind::ALL {
        insert_raw(
            c,
            kind.as_str(),
            "manual",
            "exact",
            "closed",
            Some("user_edit"),
        )
        .unwrap();
    }
    for t in TrackingMethod::ALL {
        insert_raw(
            c,
            "custom",
            t.as_str(),
            "exact",
            "closed",
            Some("user_edit"),
        )
        .unwrap();
    }
    for conf in Confidence::ALL {
        insert_raw(
            c,
            "custom",
            "manual",
            conf.as_str(),
            "closed",
            Some("user_edit"),
        )
        .unwrap();
    }
    for s in SpanStatus::ALL.iter().filter(|s| **s != SpanStatus::Open) {
        insert_raw(
            c,
            "custom",
            "manual",
            "exact",
            s.as_str(),
            Some("user_edit"),
        )
        .unwrap();
    }
    for r in EndReason::ALL {
        insert_raw(c, "custom", "manual", "exact", "closed", Some(r.as_str())).unwrap();
    }
    insert_raw(c, "custom", "manual", "exact", "open", None).unwrap();

    assert!(insert_raw(c, "browsing", "manual", "exact", "closed", Some("exited")).is_err());
    assert!(insert_raw(c, "custom", "guessed", "exact", "closed", Some("exited")).is_err());
    assert!(insert_raw(c, "custom", "manual", "low", "closed", Some("exited")).is_err());
    assert!(insert_raw(c, "custom", "manual", "exact", "paused", Some("exited")).is_err());
    assert!(insert_raw(c, "custom", "manual", "exact", "closed", Some("bored")).is_err());
    // Open/closed consistency: a closed span needs an end reason, an open one
    // must not have one.
    assert!(insert_raw(c, "custom", "manual", "exact", "closed", None).is_err());
    assert!(insert_raw(c, "custom", "manual", "exact", "open", Some("exited")).is_err());

    for kind in SubjectKind::ALL {
        c.execute(
            "INSERT INTO subjects (uuid, kind, canonical_key, detected_name, created_utc_ms, updated_utc_ms)
             VALUES (lower(hex(randomblob(4))) || '-0000-4000-8000-' || lower(hex(randomblob(6))), ?1, 'k', 'n', 0, 0)",
            [kind.as_str()],
        )
        .unwrap();
    }
    assert!(
        c.execute(
            "INSERT INTO subjects (uuid, kind, canonical_key, detected_name, created_utc_ms, updated_utc_ms)
             VALUES ('00000000-0000-4000-8000-0000000000ff', 'radio_show', 'k', 'n', 0, 0)",
            [],
        )
        .is_err()
    );
    for kind in DeviceKind::ALL {
        c.execute(
            "INSERT INTO devices (id, name, kind, first_seen_utc_ms)
             VALUES (lower(hex(randomblob(4))) || '-0000-4000-8000-' || lower(hex(randomblob(6))), 'd', ?1, 0)",
            [kind.as_str()],
        )
        .unwrap();
    }
    for kind in SourceKind::ALL {
        c.execute(
            "INSERT INTO sources (id, kind, display_name) VALUES ('s' || ?1, ?1, 'x')",
            [kind.as_str()],
        )
        .unwrap();
    }
    assert!(
        c.execute(
            "INSERT INTO sources (id, kind, display_name) VALUES ('Bad Id', 'manual', 'x')",
            []
        )
        .is_err()
    );
    // end before start
    assert!(
        c.execute(
            "UPDATE activity_spans SET status = 'closed', end_utc_ms = 5, end_tz_offset_min = 0,
                 end_reason = 'exited' WHERE status = 'open'",
            [],
        )
        .is_err()
    );
}

#[test]
fn observed_columns_are_immutable() {
    let (_t, path) = temp_db();
    let db = Database::open(&path).unwrap();
    let c = db.connection();
    insert_raw(c, "custom", "manual", "exact", "closed", Some("exited")).unwrap();
    assert!(
        c.execute("UPDATE activity_spans SET start_utc_ms = 0", [])
            .is_err()
    );
    assert!(
        c.execute("UPDATE activity_spans SET end_utc_ms = 99", [])
            .is_err()
    );
    assert!(
        c.execute("UPDATE activity_spans SET subject_id = 1", [])
            .is_err()
    );
    // Status may still change (e.g. merged in Feature 10).
    c.execute("UPDATE activity_spans SET status = 'merged'", [])
        .unwrap();
}

#[test]
fn categories_can_be_renamed_and_deleted() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(1_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    sink.emit(started(
        "windows.apps",
        1,
        app("steam.exe").with_category_hint("games"),
        ActivityKind::AppRunning,
        1_000,
    ));
    writer.flush_blocking().unwrap();
    let games: i64 = writer
        .exec_blocking(|c| {
            let id: i64 =
                c.query_row("SELECT id FROM categories WHERE key = 'games'", [], |r| {
                    r.get(0)
                })?;
            let subj: Option<i64> = c.query_row(
                "SELECT category_id FROM subjects WHERE canonical_key = 'steam.exe'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(subj, Some(id), "category hint applied");
            edits::rename_category(c, id, "Spiele")?;
            Ok(id)
        })
        .unwrap();
    writer
        .exec_blocking(move |c| {
            edits::delete_category(c, games)?;
            let subj: Option<i64> = c.query_row(
                "SELECT category_id FROM subjects WHERE canonical_key = 'steam.exe'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                subj, None,
                "deleting a category un-categorises its subjects"
            );
            Ok(())
        })
        .unwrap();
    writer.shutdown();
}

// ------------------------------------------------------------------ writer

#[test]
fn spans_open_and_close_with_tz_offsets() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(10_000, 60);
    let writer = start_writer(&path, clock.clone(), manual_config());
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    sink.emit(started(
        "windows.apps",
        1,
        app("code.exe"),
        ActivityKind::AppForeground,
        1_000,
    ));
    sink.emit(ProviderEvent::SpanHeartbeat {
        key: key("windows.apps", 1),
        at_ms: 1_500,
    });
    sink.emit(ended("windows.apps", 1, 2_000));
    writer.flush_blocking().unwrap();
    let stats = writer.shutdown();
    assert_eq!(stats.events_applied, 4);
    assert_eq!(stats.events_rejected, 0);

    let spans = all_spans(&path);
    assert_eq!(spans.len(), 1);
    let s = &spans[0];
    assert_eq!((s.start_utc_ms, s.end_utc_ms), (1_000, Some(2_000)));
    assert_eq!(
        (s.start_tz_offset_min, s.end_tz_offset_min),
        (60, Some(120))
    );
    assert_eq!(s.status, SpanStatus::Closed);
    assert_eq!(s.end_reason, Some(EndReason::Exited));
    assert_eq!(s.last_seen_utc_ms, 2_000);
    assert_eq!(s.tracking_method, TrackingMethod::Observed);
    assert_eq!(s.effective_subject_name, "code");
    assert_eq!(s.source_id, "windows.apps");
}

#[test]
fn one_open_span_per_subject_kind_device_source() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(10_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    sink.emit(register("other.observer"));
    sink.emit(started(
        "windows.apps",
        1,
        app("code.exe"),
        ActivityKind::AppRunning,
        1_000,
    ));
    // Same subject/kind/source under another key: rejected.
    sink.emit(started(
        "windows.apps",
        2,
        app("code.exe"),
        ActivityKind::AppRunning,
        1_100,
    ));
    // Same key again: rejected.
    sink.emit(started(
        "windows.apps",
        1,
        app("code.exe"),
        ActivityKind::AppRunning,
        1_200,
    ));
    // Different kind, different source: both fine.
    sink.emit(started(
        "windows.apps",
        3,
        app("code.exe"),
        ActivityKind::AppForeground,
        1_000,
    ));
    sink.emit(started(
        "other.observer",
        1,
        app("code.exe"),
        ActivityKind::AppRunning,
        1_000,
    ));
    writer.flush_blocking().unwrap();
    // After closing, a new span for the same thing may open.
    sink.emit(ended("windows.apps", 1, 2_000));
    sink.emit(started(
        "windows.apps",
        4,
        app("code.exe"),
        ActivityKind::AppRunning,
        2_500,
    ));
    writer.flush_blocking().unwrap();
    let stats = writer.shutdown();
    assert_eq!(stats.events_rejected, 2);
    let spans = all_spans(&path);
    assert_eq!(spans.len(), 4);
    assert_eq!(stats.closed_at_shutdown, 3);
    assert!(spans.iter().all(|s| s.status == SpanStatus::Closed));
}

#[test]
fn duplicate_import_is_ignored_idempotently() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(10_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(ProviderEvent::RegisterSource {
        id: src("spotify"),
        kind: SourceKind::ExternalImport,
        display_name: "Spotify".into(),
    });
    sink.emit(imported("spotify", "play-1", 1_000, 4_000));
    sink.emit(imported("spotify", "play-1", 1_000, 4_000));
    writer.flush_blocking().unwrap();
    sink.emit(imported("spotify", "play-1", 1_000, 5_000));
    sink.emit(imported("spotify", "play-2", 5_000, 6_000));
    let stats = writer.shutdown();
    assert_eq!(stats.duplicates_ignored, 2);
    assert_eq!(stats.events_rejected, 0);

    let spans = all_spans(&path);
    assert_eq!(spans.len(), 2);
    let first = &spans[0];
    assert_eq!(first.external_id.as_deref(), Some("play-1"));
    assert_eq!(first.end_utc_ms, Some(4_000), "first import wins");
    assert_eq!(first.status, SpanStatus::Closed);
    assert_eq!(first.end_reason, Some(EndReason::Imported));
    assert_eq!(
        (first.start_tz_offset_min, first.end_tz_offset_min),
        (-300, Some(-240))
    );
    let db = read(&path);
    let devices = queries::list_devices(db.connection()).unwrap();
    assert_eq!(devices.len(), 2, "the phone was created once");
    assert_eq!(first.device_id, "6f1c1a3e-0d5c-4b8e-9a0a-1f2e3d4c5b6a");
    // The track was linked to its album.
    let subjects = queries::list_subjects(db.connection(), &SubjectQuery::default()).unwrap();
    let track = subjects
        .items
        .iter()
        .find(|s| s.kind == SubjectKind::MusicTrack)
        .unwrap();
    let album = subjects
        .items
        .iter()
        .find(|s| s.kind == SubjectKind::MusicAlbum)
        .unwrap();
    assert_eq!(track.parent_subject_id, Some(album.id));
}

#[test]
fn crash_recovery_closes_open_spans_at_last_seen() {
    let (_t, path) = temp_db();
    // A previous engine opened a span, checkpointed it, then died.
    {
        let db = Database::open(&path).unwrap();
        let c = db.connection();
        spans::ensure_source(c, &src("windows.apps"), SourceKind::LocalObserver, "Apps").unwrap();
        let subject = spans::resolve_subject(c, &app("game.exe"), 1).unwrap();
        let start = SpanStart::observed(
            key("windows.apps", 1),
            app("game.exe"),
            ActivityKind::AppRunning,
            1_000,
            90,
        );
        let id = spans::insert_open_span(c, &start, subject, db.device_id(), None, 1_000).unwrap();
        spans::checkpoint_open(c, db.device_id(), 61_000).unwrap();
        spans::touch_span(c, id, 30_000).unwrap(); // older: ignored
    }
    let clock = FakeClock::new(500_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    assert_eq!(writer.stats().recovered_spans, 1);
    let stats = writer.shutdown();
    assert_eq!(stats.closed_at_shutdown, 0, "nothing was open any more");

    let s = &all_spans(&path)[0];
    assert_eq!(s.status, SpanStatus::Recovered);
    assert_eq!(s.end_reason, Some(EndReason::CrashRecovered));
    assert_eq!(s.end_utc_ms, Some(61_000), "closed at the last checkpoint");
    assert_eq!(s.end_tz_offset_min, Some(90));
}

#[test]
fn checkpoint_extends_last_seen_only_while_spans_are_open() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(1_000, 0);
    let config = WriterConfig {
        flush_interval: Duration::from_millis(10),
        checkpoint_interval: Duration::from_millis(50),
        ..WriterConfig::default()
    };
    let writer = start_writer(&path, clock.clone(), config);
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    writer.flush_blocking().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        writer.stats().checkpoints,
        0,
        "no timer while nothing is open"
    );

    sink.emit(started(
        "windows.apps",
        1,
        app("x.exe"),
        ActivityKind::AppRunning,
        1_000,
    ));
    writer.flush_blocking().unwrap();
    clock.set(90_000);
    std::thread::sleep(Duration::from_millis(300));
    assert!(writer.stats().checkpoints >= 1);
    assert_eq!(all_spans(&path)[0].last_seen_utc_ms, 90_000);

    sink.emit(ended("windows.apps", 1, 95_000));
    writer.flush_blocking().unwrap();
    let after_close = writer.stats().checkpoints;
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        writer.stats().checkpoints,
        after_close,
        "timer stops once nothing is open"
    );
    writer.shutdown();
}

#[test]
fn writer_batches_and_flushes_on_shutdown() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(100_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    for i in 0..50u64 {
        let exe = format!("app{i}.exe");
        sink.emit(started(
            "windows.apps",
            i,
            app(&exe),
            ActivityKind::AppRunning,
            1_000 + i as i64,
        ));
    }
    std::thread::sleep(Duration::from_millis(150));
    {
        let db = read(&path);
        assert_eq!(
            count(db.connection(), "SELECT count(*) FROM activity_spans"),
            0,
            "still batched"
        );
    }
    assert_eq!(writer.stats().batches_committed, 0);
    let stats = writer.shutdown();
    assert_eq!(
        stats.batches_committed, 1,
        "one transaction for the whole batch"
    );
    assert_eq!(stats.events_applied, 51);
    assert_eq!(stats.closed_at_shutdown, 50);
    let spans = all_spans(&path);
    assert_eq!(spans.len(), 50);
    for s in &spans {
        assert_eq!(s.status, SpanStatus::Closed);
        assert_eq!(s.end_reason, Some(EndReason::Shutdown));
        assert_eq!(s.end_utc_ms, Some(100_000));
    }
}

#[test]
fn writer_commits_when_the_batch_is_full_or_the_window_passes() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(100_000, 0);
    let config = WriterConfig {
        flush_interval: Duration::from_millis(100),
        max_batch: 10,
        ..manual_config()
    };
    let writer = start_writer(&path, clock, config);
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    for i in 0..24u64 {
        sink.emit(started(
            "windows.apps",
            i,
            app(&format!("a{i}.exe")),
            ActivityKind::AppRunning,
            1_000,
        ));
    }
    std::thread::sleep(Duration::from_millis(600));
    let stats = writer.stats();
    assert_eq!(stats.batches_committed, 3, "10 + 10 by size, 5 by time");
    assert_eq!(stats.events_applied, 25);
    writer.shutdown();
}

#[test]
fn writer_survives_bad_events() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(100_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    let sink = writer.sink();
    // Unregistered source.
    sink.emit(started(
        "ghost",
        1,
        app("a.exe"),
        ActivityKind::AppRunning,
        1_000,
    ));
    sink.emit(register("windows.apps"));
    // Privacy: a path as application key, a URL as website key.
    sink.emit(started(
        "windows.apps",
        1,
        SubjectRef::new(SubjectKind::Application, r"C:\Users\me\a.exe", "a"),
        ActivityKind::AppRunning,
        1_000,
    ));
    sink.emit(started(
        "windows.apps",
        2,
        SubjectRef::new(SubjectKind::Website, "https://example.com/secret", "x"),
        ActivityKind::WebActive,
        1_000,
    ));
    // Unknown keys.
    sink.emit(ended("windows.apps", 99, 2_000));
    sink.emit(ProviderEvent::SpanHeartbeat {
        key: key("windows.apps", 98),
        at_ms: 2_000,
    });
    // Bad time zone.
    sink.emit(ProviderEvent::SpanStarted(SpanStart::observed(
        key("windows.apps", 3),
        app("b.exe"),
        ActivityKind::AppRunning,
        1_000,
        2_000,
    )));
    // Import that ends before it starts / with an observed tracking method.
    sink.emit(imported("windows.apps", "x", 5_000, 1_000));
    let mut wrong_method = imported("windows.apps", "y", 1_000, 2_000);
    if let ProviderEvent::SpanImported(s) = &mut wrong_method {
        s.tracking = TrackingMethod::Observed;
    }
    sink.emit(wrong_method);
    // And a good one after all that.
    sink.emit(started(
        "windows.apps",
        4,
        app("good.exe"),
        ActivityKind::AppRunning,
        1_000,
    ));
    writer.flush_blocking().unwrap();
    let stats = writer.shutdown();
    assert_eq!(stats.events_rejected, 8);
    assert_eq!(stats.events_applied, 2);
    assert_eq!(stats.batches_committed, 1);
    let spans = all_spans(&path);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].effective_subject_name, "good");
    // Nothing of the rejected subjects was left behind.
    let db = read(&path);
    assert_eq!(count(db.connection(), "SELECT count(*) FROM subjects"), 1);
}

#[test]
fn provider_metadata_is_stored_and_guarded() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(100_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    let meta = ProviderMetadata::new()
        .with(MetaKey::ExeName, "code.exe")
        .unwrap()
        .with(MetaKey::Publisher, "Microsoft Corporation")
        .unwrap();
    let mut start = SpanStart::observed(
        key("windows.apps", 1),
        app("code.exe"),
        ActivityKind::AppRunning,
        1_000,
        0,
    );
    start.metadata = Some(meta.clone());
    sink.emit(ProviderEvent::SpanStarted(start));
    writer.flush_blocking().unwrap();
    // The database itself refuses non-object or oversized metadata.
    writer
        .exec_blocking(|c| {
            assert!(
                c.execute("UPDATE activity_spans SET provider_metadata = '[1]'", [])
                    .is_err()
            );
            assert!(
                c.execute(
                    "UPDATE activity_spans SET provider_metadata = 'not json'",
                    []
                )
                .is_err()
            );
            let big = format!("{{\"a\":\"{}\"}}", "x".repeat(5000));
            assert!(
                c.execute("UPDATE activity_spans SET provider_metadata = ?1", [big])
                    .is_err()
            );
            Ok(())
        })
        .unwrap();
    writer.shutdown();
    let db = read(&path);
    let id = all_spans(&path)[0].id;
    let detail = queries::get_span(db.connection(), id).unwrap().unwrap();
    let stored = detail.provider_metadata.unwrap();
    assert_eq!(ProviderMetadata::from_json(&stored).unwrap(), meta);
}

// ------------------------------------------------------------------ corrections

/// Two closed spans: code.exe foreground [1000, 5000) and notepad [6000, 8000).
fn two_closed_spans(path: &Path) -> (i64, i64, i64, i64) {
    let clock = FakeClock::new(100_000, 0);
    let writer = start_writer(path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    sink.emit(started(
        "windows.apps",
        1,
        app("code.exe"),
        ActivityKind::AppForeground,
        1_000,
    ));
    sink.emit(ended("windows.apps", 1, 5_000));
    sink.emit(started(
        "windows.apps",
        2,
        app("notepad.exe"),
        ActivityKind::AppForeground,
        6_000,
    ));
    sink.emit(ended("windows.apps", 2, 8_000));
    writer.shutdown();
    let spans = all_spans(path);
    (
        spans[0].id,
        spans[1].id,
        spans[0].subject_id,
        spans[1].subject_id,
    )
}

#[test]
fn corrections_never_alter_originals_and_the_view_applies_them() {
    let (_t, path) = temp_db();
    let (span, other, _code, notepad) = two_closed_spans(&path);
    let mut db = Database::open(&path).unwrap();
    let original: (i64, i64, i64) = db
        .connection()
        .query_row(
            "SELECT subject_id, start_utc_ms, end_utc_ms FROM activity_spans WHERE id = ?1",
            [span],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();

    let correction = SpanCorrection {
        start_utc_ms: Some(2_000),
        end_utc_ms: None,
        subject_id: Some(notepad),
        excluded: false,
        note: Some("was actually notepad".into()),
    };
    edits::set_span_correction(db.connection_mut(), span, &correction, 200_000).unwrap();
    // Invalid corrections are refused.
    let bad = SpanCorrection {
        start_utc_ms: Some(9_000),
        ..SpanCorrection::default()
    };
    assert!(edits::set_span_correction(db.connection_mut(), span, &bad, 200_001).is_err());
    assert!(
        edits::set_span_correction(
            db.connection_mut(),
            span,
            &SpanCorrection {
                subject_id: Some(9_999),
                ..SpanCorrection::default()
            },
            200_002
        )
        .is_err()
    );

    let after: (i64, i64, i64) = db
        .connection()
        .query_row(
            "SELECT subject_id, start_utc_ms, end_utc_ms FROM activity_spans WHERE id = ?1",
            [span],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(after, original, "original columns untouched");

    let rec = queries::get_span_record(db.connection(), span)
        .unwrap()
        .unwrap();
    assert_eq!(
        (rec.subject_id, rec.start_utc_ms, rec.end_utc_ms),
        (original.0, 1_000, Some(5_000))
    );
    assert_eq!(rec.effective_subject_id, notepad);
    assert_eq!(rec.effective_subject_name, "notepad");
    assert_eq!(
        (rec.effective_start_utc_ms, rec.effective_end_utc_ms),
        (2_000, Some(5_000))
    );
    assert!(rec.corrected);
    assert!(!rec.excluded);

    // Subject filter matches the effective subject.
    let by_notepad = queries::list_spans(
        db.connection(),
        &SpanQuery {
            subject_id: Some(notepad),
            ..SpanQuery::default()
        },
    )
    .unwrap();
    assert_eq!(by_notepad.total, 2);

    // Second change, then clearing: three history entries, newest first.
    edits::set_span_correction(
        db.connection_mut(),
        span,
        &SpanCorrection {
            excluded: true,
            ..correction.clone()
        },
        300_000,
    )
    .unwrap();
    edits::set_span_correction(
        db.connection_mut(),
        span,
        &SpanCorrection::default(),
        400_000,
    )
    .unwrap();
    let detail = queries::get_span(db.connection(), span).unwrap().unwrap();
    assert!(detail.correction.is_none());
    assert_eq!(detail.history_total, 3);
    assert_eq!(detail.history[0].changed_utc_ms, 400_000);
    assert!(detail.history[0].after.is_null());
    assert_eq!(detail.history[2].before, serde_json::Value::Null);
    assert_eq!(detail.history[2].after["note"], "was actually notepad");
    assert!(!detail.span.corrected);
    assert_eq!(detail.span.effective_start_utc_ms, 1_000);

    // Open spans cannot be corrected; unknown spans are not found.
    assert!(edits::set_span_correction(db.connection_mut(), 12_345, &correction, 1).is_err());
    let _ = other;
}

#[test]
fn excluded_subjects_and_spans_are_flagged_and_left_out_of_totals() {
    let (_t, path) = temp_db();
    let (span, other, code, _notepad) = two_closed_spans(&path);
    let mut db = Database::open(&path).unwrap();
    edits::set_span_correction(
        db.connection_mut(),
        other,
        &SpanCorrection {
            excluded: true,
            ..SpanCorrection::default()
        },
        1,
    )
    .unwrap();
    let rec = queries::get_span_record(db.connection(), other)
        .unwrap()
        .unwrap();
    assert!(rec.span_excluded && rec.excluded && !rec.subject_excluded);

    edits::set_subject_excluded(db.connection(), code, true, 2).unwrap();
    let rec = queries::get_span_record(db.connection(), span)
        .unwrap()
        .unwrap();
    assert!(rec.subject_excluded && rec.excluded && !rec.span_excluded);

    let totals = queries::totals(
        db.connection(),
        &TotalsQuery {
            from_ms: 0,
            to_ms: 100_000,
            group_by: TotalsGroupBy::Kind,
            limit: 100,
        },
        100_000,
    )
    .unwrap();
    assert!(totals.rows.is_empty(), "both spans excluded: {totals:?}");

    // Excluded subjects are hidden from the subject list unless asked for.
    let visible = queries::list_subjects(db.connection(), &SubjectQuery::default()).unwrap();
    assert_eq!(visible.total, 1);
    let all = queries::list_subjects(
        db.connection(),
        &SubjectQuery {
            include_excluded: true,
            search: Some("CODE".into()),
            ..SubjectQuery::default()
        },
    )
    .unwrap();
    assert_eq!(all.total, 1);
    assert!(all.items[0].excluded);

    // Tags show up on the span.
    let tag = edits::ensure_tag(db.connection(), "work", 3).unwrap();
    assert_eq!(edits::ensure_tag(db.connection(), "WORK", 4).unwrap(), tag);
    edits::tag_span(db.connection(), span, tag).unwrap();
    let detail = queries::get_span(db.connection(), span).unwrap().unwrap();
    assert_eq!(detail.tags.len(), 1);
    assert_eq!(detail.tags[0].name, "work");
}

// ------------------------------------------------------------------ totals

/// Records the given spans (one subject per exe) through the writer.
fn seed(path: &Path, spans_in: &[(&str, ActivityKind, i64, Option<i64>)]) {
    let now = spans_in
        .iter()
        .map(|&(_, _, start, end)| end.unwrap_or(start))
        .max()
        .unwrap_or_default()
        .max(1_000_000);
    let clock = FakeClock::new(now, 0);
    let writer = start_writer(path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    for (i, (exe, kind, start, end)) in spans_in.iter().enumerate() {
        sink.emit(started("windows.apps", i as u64, app(exe), *kind, *start));
        if let Some(end) = end {
            sink.emit(ended("windows.apps", i as u64, *end));
        }
    }
    writer.shutdown();
}

fn totals(
    path: &Path,
    from: i64,
    to: i64,
    group_by: TotalsGroupBy,
) -> twologit_core::query::Totals {
    let db = read(path);
    queries::totals(
        db.connection(),
        &TotalsQuery {
            from_ms: from,
            to_ms: to,
            group_by,
            limit: 500,
        },
        2_000_000,
    )
    .unwrap()
}

fn metric_total(t: &twologit_core::query::Totals, metric: TotalMetric) -> i64 {
    t.rows
        .iter()
        .filter(|r| r.metric == metric)
        .map(|r| r.total_ms)
        .sum()
}

#[test]
fn reports_use_foreground_time_and_uncapped_period_totals() {
    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;
    let (_tmp, path) = temp_db();
    let names: Vec<_> = (0..501).map(|i| format!("short-{i}.exe")).collect();
    let mut spans: Vec<_> = names
        .iter()
        .map(|name| {
            (
                name.as_str(),
                ActivityKind::AppForeground,
                DAY + HOUR,
                Some(DAY + HOUR + 1_000),
            )
        })
        .collect();
    for day in [0, DAY] {
        spans.extend([
            (
                "ranked.exe",
                ActivityKind::AppForeground,
                day + HOUR,
                Some(day + 2 * HOUR),
            ),
            (
                "ranked.exe",
                ActivityKind::AppRunning,
                day + 2 * HOUR,
                Some(day + 7 * HOUR),
            ),
            (
                "background.exe",
                ActivityKind::AppRunning,
                day + 2 * HOUR,
                Some(day + 8 * HOUR),
            ),
        ]);
    }
    seed(&path, &spans);
    let db = read(&path);
    let current = TotalsQuery {
        from_ms: DAY,
        to_ms: 2 * DAY,
        group_by: TotalsGroupBy::Subject,
        limit: 500,
    };
    let report = |q: &TotalsQuery| queries::report_totals(db.connection(), q, 2 * DAY).unwrap();
    let ranking = report(&current);
    assert!(ranking.truncated);
    assert_eq!(ranking.rows.len(), 500);
    let top = &ranking.rows[0];
    assert_eq!(top.subject_name.as_deref(), Some("ranked"));
    assert!(top.subject_id.unwrap() > 500);
    assert_eq!(top.subject_kind, Some(SubjectKind::Application));
    assert_eq!(top.total_ms, HOUR);
    assert_eq!(top.span_count, 1);
    assert_eq!(top.last_active_ms, Some(DAY + 2 * HOUR));
    assert!(
        ranking
            .rows
            .iter()
            .all(|r| r.metric == TotalMetric::AppForeground)
    );

    let summary = TotalsQuery {
        group_by: TotalsGroupBy::Kind,
        ..current
    };
    let totals = report(&summary);
    assert_eq!(totals.rows.len(), 1);
    // All 501 short apps overlap the ranked one: that hour counts once.
    assert_eq!(totals.rows[0].total_ms, HOUR);
    let previous = report(&TotalsQuery {
        from_ms: 0,
        to_ms: DAY,
        ..summary
    });
    assert_eq!(previous.rows.len(), 1);
    assert_eq!(previous.rows[0].total_ms, HOUR);

    let mut daily = ActivityDailyQuery {
        day_boundaries_ms: vec![0, DAY, 2 * DAY],
        view: ActivityDailyView::Report,
    };
    assert_eq!(
        queries::activity_daily(db.connection(), &daily, 2 * DAY).unwrap(),
        [HOUR, HOUR]
    );
    daily.view = ActivityDailyView::Calendar;
    assert_eq!(
        queries::activity_daily(db.connection(), &daily, 2 * DAY).unwrap(),
        [7 * HOUR, 7 * HOUR]
    );
}

#[test]
fn totals_are_per_kind_and_clipped_to_the_range() {
    let (_t, path) = temp_db();
    seed(
        &path,
        &[
            ("a.exe", ActivityKind::AppRunning, 0, Some(10_000)),
            ("a.exe", ActivityKind::AppForeground, 2_000, Some(4_000)),
            ("b.exe", ActivityKind::AppRunning, 8_000, Some(20_000)),
            ("b.exe", ActivityKind::AppForeground, 9_000, Some(12_000)),
            ("c.exe", ActivityKind::GameSession, 30_000, Some(40_000)),
        ],
    );
    let t = totals(&path, 3_000, 11_000, TotalsGroupBy::Kind);
    // Running: a [3000,10000) = 7000, b [8000,11000) = 3000.
    assert_eq!(metric_total(&t, TotalMetric::AppRunning), 10_000);
    // Foreground: a [3000,4000) = 1000, b [9000,11000) = 2000.
    assert_eq!(metric_total(&t, TotalMetric::AppForeground), 3_000);
    // Background: 10000 - 3000.
    assert_eq!(metric_total(&t, TotalMetric::BackgroundRuntime), 7_000);
    assert_eq!(
        metric_total(&t, TotalMetric::GameSession),
        0,
        "outside the range"
    );
    // One row per metric: kinds are never mixed.
    let mut metrics: Vec<_> = t.rows.iter().map(|r| r.metric).collect();
    metrics.dedup();
    assert_eq!(metrics.len(), t.rows.len());
    assert!(t.rows.iter().all(|r| r.subject_id.is_none()));

    let t = totals(&path, 0, 100_000, TotalsGroupBy::Subject);
    let row = |m: TotalMetric, name: &str| {
        t.rows
            .iter()
            .find(|r| r.metric == m && r.subject_name.as_deref() == Some(name))
            .map(|r| r.total_ms)
    };
    assert_eq!(row(TotalMetric::AppRunning, "a"), Some(10_000));
    assert_eq!(row(TotalMetric::AppForeground, "a"), Some(2_000));
    assert_eq!(row(TotalMetric::BackgroundRuntime, "a"), Some(8_000));
    assert_eq!(row(TotalMetric::BackgroundRuntime, "b"), Some(9_000));
    assert_eq!(row(TotalMetric::GameSession, "c"), Some(10_000));
    assert!(
        t.rows.windows(2).all(|w| w[0].total_ms >= w[1].total_ms),
        "largest first"
    );

    // Limit and truncation.
    let db = read(&path);
    let limited = queries::totals(
        db.connection(),
        &TotalsQuery {
            from_ms: 0,
            to_ms: 100_000,
            group_by: TotalsGroupBy::Subject,
            limit: 2,
        },
        0,
    )
    .unwrap();
    assert_eq!(limited.rows.len(), 2);
    assert!(limited.truncated);
    assert!(
        queries::totals(
            db.connection(),
            &TotalsQuery {
                from_ms: 10,
                to_ms: 0,
                group_by: TotalsGroupBy::Kind,
                limit: 2
            },
            0
        )
        .is_err()
    );
}

#[test]
fn background_runtime_handles_overlapping_foreground_spans_and_gaps() {
    let (_t, path) = temp_db();
    // Running twice with a gap; foreground spans overlap each other, reach
    // into the gap and outside the running time.
    let clock = FakeClock::new(1_000_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    sink.emit(register("second.observer"));
    let spans_in = [
        ("windows.apps", ActivityKind::AppRunning, 0, 10_000),
        ("windows.apps", ActivityKind::AppRunning, 20_000, 30_000),
        ("windows.apps", ActivityKind::AppForeground, 2_000, 6_000),
        // Overlaps the previous foreground span (another source).
        ("second.observer", ActivityKind::AppForeground, 4_000, 8_000),
        // In the gap: no running time to subtract from.
        ("windows.apps", ActivityKind::AppForeground, 12_000, 15_000),
        // Straddles the start of the second run.
        ("windows.apps", ActivityKind::AppForeground, 18_000, 22_000),
    ];
    for (i, (source, kind, start, end)) in spans_in.iter().enumerate() {
        sink.emit(started(source, i as u64, app("x.exe"), *kind, *start));
        sink.emit(ended(source, i as u64, *end));
    }
    // Another app's foreground time never reduces x.exe's background time.
    sink.emit(started(
        "windows.apps",
        100,
        app("y.exe"),
        ActivityKind::AppForeground,
        0,
    ));
    sink.emit(ended("windows.apps", 100, 30_000));
    writer.shutdown();

    let db = read(&path);
    let bg = queries::background_runtime(db.connection(), 0, 100_000, 0).unwrap();
    assert_eq!(bg.len(), 1);
    // Running 20000; foreground inside running: [2000,8000) + [20000,22000) = 8000.
    assert_eq!(bg[0].background_ms, 12_000);
    assert_eq!(bg[0].running_spans, 2);

    // Clipped: [5000, 25000): running [5000,10000)+[20000,25000) = 10000;
    // foreground inside: [5000,8000) + [20000,22000) = 5000.
    let bg = queries::background_runtime(db.connection(), 5_000, 25_000, 0).unwrap();
    assert_eq!(bg[0].background_ms, 5_000);
    // A range in the gap has no background runtime.
    let bg = queries::background_runtime(db.connection(), 11_000, 19_000, 0).unwrap();
    assert!(bg.is_empty());
}

#[test]
fn open_spans_count_until_now_in_totals() {
    let (_t, path) = temp_db();
    let db = Database::open(&path).unwrap();
    let c = db.connection();
    spans::ensure_source(c, &src("windows.apps"), SourceKind::LocalObserver, "Apps").unwrap();
    let subject = spans::resolve_subject(c, &app("live.exe"), 1).unwrap();
    let start = SpanStart::observed(
        key("windows.apps", 1),
        app("live.exe"),
        ActivityKind::AppRunning,
        1_000,
        0,
    );
    spans::insert_open_span(c, &start, subject, db.device_id(), None, 1_000).unwrap();
    let t = queries::totals(
        c,
        &TotalsQuery {
            from_ms: 0,
            to_ms: 10_000,
            group_by: TotalsGroupBy::Kind,
            limit: 10,
        },
        4_000,
    )
    .unwrap();
    assert_eq!(metric_total(&t, TotalMetric::AppRunning), 3_000);
    assert_eq!(metric_total(&t, TotalMetric::BackgroundRuntime), 3_000);
    // Open spans reach into the future for overlap filters.
    let open = queries::list_spans(
        c,
        &SpanQuery {
            from_ms: Some(1_000_000),
            status: Some(SpanStatus::Open),
            ..SpanQuery::default()
        },
    )
    .unwrap();
    assert_eq!(open.total, 1);
}

#[test]
fn list_queries_paginate_and_validate() {
    let (_t, path) = temp_db();
    seed(
        &path,
        &(0..30)
            .map(|i| {
                (
                    "p.exe",
                    ActivityKind::AppForeground,
                    i * 100,
                    Some(i * 100 + 50),
                )
            })
            .collect::<Vec<_>>(),
    );
    let db = read(&path);
    let page = queries::list_spans(
        db.connection(),
        &SpanQuery {
            limit: 10,
            offset: 25,
            ..SpanQuery::default()
        },
    )
    .unwrap();
    assert_eq!(page.total, 30);
    assert_eq!(page.items.len(), 5);
    assert_eq!(page.items[0].start_utc_ms, 400, "newest first");
    let ranged = queries::list_spans(
        db.connection(),
        &SpanQuery {
            from_ms: Some(1_000),
            to_ms: Some(1_500),
            kind: Some(ActivityKind::AppForeground),
            ..SpanQuery::default()
        },
    )
    .unwrap();
    assert_eq!(ranged.total, 5, "spans overlapping [1000, 1500)");
    for limit in [0, 501] {
        assert!(
            queries::list_spans(
                db.connection(),
                &SpanQuery {
                    limit,
                    ..SpanQuery::default()
                }
            )
            .is_err()
        );
    }
    assert!(
        queries::list_subjects(
            db.connection(),
            &SubjectQuery {
                search: Some("x".repeat(101)),
                ..SubjectQuery::default()
            }
        )
        .is_err()
    );
    // LIKE wildcards in the search are literal.
    let none = queries::list_subjects(
        db.connection(),
        &SubjectQuery {
            search: Some("%".into()),
            ..SubjectQuery::default()
        },
    )
    .unwrap();
    assert_eq!(none.total, 0);
}

#[test]
fn close_all_open_api_closes_with_reason() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(50_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    sink.emit(started(
        "windows.apps",
        1,
        app("a.exe"),
        ActivityKind::AppRunning,
        1_000,
    ));
    sink.emit(started(
        "windows.apps",
        2,
        app("b.exe"),
        ActivityKind::AppRunning,
        2_000,
    ));
    assert_eq!(
        writer
            .close_all_open_blocking(30_000, 60, EndReason::Sleep)
            .unwrap(),
        2
    );
    // Old keys are gone; a provider starts new spans after resume.
    sink.emit(ended("windows.apps", 1, 40_000));
    sink.emit(started(
        "windows.apps",
        3,
        app("a.exe"),
        ActivityKind::AppRunning,
        45_000,
    ));
    let stats = writer.shutdown();
    assert_eq!(stats.events_rejected, 1);
    let spans = all_spans(&path);
    assert_eq!(spans.len(), 3);
    assert_eq!(spans[0].end_reason, Some(EndReason::Sleep));
    assert_eq!(spans[0].end_utc_ms, Some(30_000));
    assert_eq!(spans[0].end_tz_offset_min, Some(60));
    assert_eq!(spans[2].end_reason, Some(EndReason::Shutdown));
}

#[test]
fn read_only_connection_refuses_writes_and_old_schemas() {
    let (_t, path) = temp_db();
    drop(Database::open(&path).unwrap());
    let ro = read(&path);
    assert!(
        ro.connection()
            .execute("DELETE FROM categories", [])
            .is_err()
    );
    let (_t2, old) = temp_db();
    {
        let mut conn = Connection::open(&old).unwrap();
        migrations::migrate_with(&mut conn, &MIGRATIONS[..1]).unwrap();
    }
    assert!(matches!(
        ReadOnlyDatabase::open(&old),
        Err(twologit_storage::Error::SchemaMismatch {
            found: 1,
            expected
        }) if expected == migrations::latest_version()
    ));
}

// ------------------------------------------------------------------ review fixes

#[test]
fn disk_full_keeps_the_batch_and_commits_after_space_frees_up() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(100_000, 0);
    let config = WriterConfig {
        flush_interval: Duration::from_secs(3600),
        max_batch: 50,
        retry_interval: Duration::from_secs(3600),
        ..WriterConfig::default()
    };
    let writer = start_writer(&path, clock, config);
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    writer.flush_blocking().unwrap();
    // Cap the file at its current size: the next growth fails with SQLITE_FULL.
    writer
        .exec_blocking(|c| {
            let pages: i64 = c.pragma_query_value(None, "page_count", |r| r.get(0))?;
            c.execute_batch(&format!("PRAGMA max_page_count = {pages}"))?;
            Ok(())
        })
        .unwrap();
    for i in 0..300u64 {
        let name = format!("{i:03}{}", "n".repeat(200));
        let subject = SubjectRef::new(SubjectKind::Application, format!("app{i}.exe"), name);
        sink.emit(started(
            "windows.apps",
            i,
            subject,
            ActivityKind::AppRunning,
            1_000,
        ));
    }
    std::thread::sleep(Duration::from_millis(300));
    let stats = writer.stats();
    assert_eq!(
        stats.commit_failures, 1,
        "the full batch failed once and was not retried per event"
    );
    assert_eq!(
        stats.events_rejected, 0,
        "environment errors never reject events"
    );
    assert_eq!(stats.events_applied, 1);

    // Free space (the job's preceding flush fails once more), then commit.
    writer
        .exec_blocking(|c| {
            c.execute_batch("PRAGMA max_page_count = 1073741823")?;
            Ok(())
        })
        .unwrap();
    writer.flush_blocking().unwrap();
    let stats = writer.shutdown();
    assert_eq!(stats.events_rejected, 0);
    assert_eq!(stats.events_dropped, 0);
    assert_eq!(stats.events_applied, 301);
    assert_eq!(all_spans(&path).len(), 300, "no span was lost");
}

#[test]
fn panicking_jobs_do_not_kill_the_writer() {
    let (_t, path) = temp_db();
    let writer = start_writer(&path, FakeClock::new(100_000, 0), manual_config());
    writer
        .exec(|c| {
            c.execute_batch("BEGIN").unwrap();
            panic!("job failure (expected in this test)");
        })
        .unwrap();
    writer.flush(|_| panic!("reply failure (expected in this test)"));
    let n: i64 = writer
        .exec_blocking(|c| {
            assert!(
                c.is_autocommit(),
                "the panicked job's transaction was rolled back"
            );
            Ok(c.query_row("SELECT count(*) FROM categories", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(n, 8);
    writer.sink().emit(register("windows.apps"));
    writer.flush_blocking().unwrap();
    assert_eq!(writer.shutdown().events_applied, 1);
}

#[test]
fn future_times_are_clamped_to_now() {
    let (_t, path) = temp_db();
    let clock = FakeClock::new(100_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(register("windows.apps"));
    sink.emit(started(
        "windows.apps",
        1,
        app("a.exe"),
        ActivityKind::AppRunning,
        1_000,
    ));
    sink.emit(ProviderEvent::SpanHeartbeat {
        key: key("windows.apps", 1),
        at_ms: 50_000_000,
    });
    sink.emit(ended("windows.apps", 1, 90_000_000));
    // Within the slack: kept as is.
    sink.emit(started(
        "windows.apps",
        2,
        app("b.exe"),
        ActivityKind::AppRunning,
        120_000,
    ));
    sink.emit(ended("windows.apps", 2, 150_000));
    sink.emit(ProviderEvent::RegisterSource {
        id: src("spotify"),
        kind: SourceKind::ExternalImport,
        display_name: "Spotify".into(),
    });
    sink.emit(imported("spotify", "future", 80_000_000, 90_000_000));
    writer.shutdown();
    let spans = all_spans(&path);
    assert_eq!(spans[0].end_utc_ms, Some(100_000));
    assert_eq!(spans[0].last_seen_utc_ms, 100_000);
    assert_eq!(
        (spans[1].start_utc_ms, spans[1].end_utc_ms),
        (120_000, Some(150_000))
    );
    assert_eq!(
        (spans[2].start_utc_ms, spans[2].end_utc_ms),
        (100_000, Some(100_000))
    );
}

#[test]
fn subject_parent_cycles_are_refused() {
    let (_t, path) = temp_db();
    let writer = start_writer(&path, FakeClock::new(100_000, 0), manual_config());
    let sink = writer.sink();
    sink.emit(register("media"));
    let album = SubjectRef::new(SubjectKind::MusicAlbum, "album", "Album");
    let track = SubjectRef::new(SubjectKind::MusicTrack, "track", "Track");
    sink.emit(started(
        "media",
        1,
        track.clone().with_parent(album.clone()),
        ActivityKind::MediaPlayback,
        1_000,
    ));
    // The reverse link would make a cycle: the span is recorded, the link is not.
    sink.emit(started(
        "media",
        2,
        album.clone().with_parent(track.clone()),
        ActivityKind::MediaPlayback,
        1_000,
    ));
    let stats = writer.shutdown();
    assert_eq!(stats.events_rejected, 0);
    let db = read(&path);
    let subjects = queries::list_subjects(db.connection(), &SubjectQuery::default()).unwrap();
    let get = |k: SubjectKind| subjects.items.iter().find(|s| s.kind == k).unwrap();
    assert_eq!(
        get(SubjectKind::MusicTrack).parent_subject_id,
        Some(get(SubjectKind::MusicAlbum).id)
    );
    assert_eq!(get(SubjectKind::MusicAlbum).parent_subject_id, None);
    assert_eq!(all_spans(&path).len(), 2);
}

#[test]
fn a_changed_device_id_demotes_the_old_local_device() {
    let (_t, path) = temp_db();
    let old = Database::open(&path).unwrap().device_id().to_owned();
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE app_meta SET value = '11111111-2222-4333-8444-555555555555' WHERE key = 'device_id'",
            [],
        )
        .unwrap();
    }
    let db = Database::open(&path).expect("a changed device id never blocks opening");
    assert_eq!(db.device_id(), "11111111-2222-4333-8444-555555555555");
    let devices = queries::list_devices(db.connection()).unwrap();
    assert_eq!(devices.len(), 2);
    assert!(devices.iter().any(|d| d.id == db.device_id() && d.is_local));
    assert!(devices.iter().any(|d| d.id == old && !d.is_local));
}

#[test]
fn zero_length_spans_count_nowhere() {
    let (_t, path) = temp_db();
    seed(
        &path,
        &[
            ("z.exe", ActivityKind::AppRunning, 5_000, Some(5_000)),
            ("z.exe", ActivityKind::AppForeground, 5_000, Some(5_000)),
            ("y.exe", ActivityKind::AppRunning, 0, Some(1_000)),
        ],
    );
    let t = totals(&path, 0, 10_000, TotalsGroupBy::Subject);
    assert!(
        t.rows
            .iter()
            .all(|r| r.subject_name.as_deref() != Some("z")),
        "{t:?}"
    );
    let running = t
        .rows
        .iter()
        .find(|r| r.metric == TotalMetric::AppRunning)
        .unwrap();
    assert_eq!(running.span_count, 1);
    let bg = t
        .rows
        .iter()
        .find(|r| r.metric == TotalMetric::BackgroundRuntime)
        .unwrap();
    assert_eq!((bg.total_ms, bg.span_count), (1_000, 1));
}

#[test]
fn application_subjects_for_the_tracker() {
    let (_tmp, path) = temp_db();
    let clock = FakeClock::new(10_000, 0);
    let writer = start_writer(&path, clock, manual_config());
    let sink = writer.sink();
    sink.emit(register("t"));
    sink.emit(started(
        "t",
        1,
        app("a.exe"),
        ActivityKind::AppRunning,
        1_000,
    ));
    sink.emit(ended("t", 1, 2_000));
    sink.emit(started(
        "t",
        2,
        app("a.exe"),
        ActivityKind::AppRunning,
        3_000,
    ));
    sink.emit(ended("t", 2, 5_000));
    // Foreground spans do not count as running.
    sink.emit(started(
        "t",
        3,
        app("a.exe"),
        ActivityKind::AppForeground,
        6_000,
    ));
    sink.emit(ended("t", 3, 7_000));
    sink.emit(started(
        "t",
        4,
        app("b.exe"),
        ActivityKind::AppForeground,
        1_000,
    ));
    sink.emit(started(
        "t",
        5,
        SubjectRef::website("example.com").unwrap(),
        ActivityKind::WebActive,
        1_000,
    ));
    writer.flush_blocking().unwrap();
    let b_id = writer
        .exec_blocking(|conn| {
            Ok(conn.query_row(
                "SELECT id FROM subjects WHERE canonical_key = 'b.exe'",
                [],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .unwrap();
    writer
        .exec_blocking(move |conn| edits::set_subject_excluded(conn, b_id, true, 9_000))
        .unwrap();
    let mut subjects = writer
        .exec_blocking(|conn| queries::application_subjects(conn))
        .unwrap();
    subjects.sort_by(|a, b| a.canonical_key.cmp(&b.canonical_key));
    assert_eq!(
        subjects,
        [
            queries::AppSubjectState {
                canonical_key: "a.exe".into(),
                excluded: false,
                last_running_end_utc_ms: Some(5_000),
            },
            queries::AppSubjectState {
                canonical_key: "b.exe".into(),
                excluded: true,
                last_running_end_utc_ms: None,
            },
        ]
    );
    writer.shutdown();
}
