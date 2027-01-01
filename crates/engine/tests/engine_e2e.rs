//! Starts a real engine (real SQLite file in a temp dir, real named pipe) and
//! talks to it with the real client.

use std::time::Duration;

use twologit_core::{
    ActivityKind, AppPaths, EndReason, ProviderEvent, SourceId, SourceKind, SpanKey, SpanStart,
    SubjectKind, SubjectRef,
};
use twologit_engine::{Engine, EngineError, EngineOptions, EngineSettings};
use twologit_ipc::model::{
    SpanQuery, SpanStatus, SubjectQuery, TotalMetric, TotalsGroupBy, TotalsQuery,
};
use twologit_ipc::{Client, ErrorCode, IpcError};
use twologit_storage::{ReadOnlyDatabase, queries};

#[tokio::test]
async fn engine_serves_status_and_shuts_down_on_request() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.engine.{}", std::process::id());

    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings::without_tracking(),
    })
    .expect("engine starts");

    let mut client = Client::connect(&pipe_name).await.unwrap();
    client.ping().await.unwrap();
    let status = client.status().await.unwrap();
    assert_eq!(status.engine_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(status.pid, std::process::id());
    assert_eq!(status.db_schema_version, 12);
    assert_eq!(status.provider_count, 0);

    assert!(paths.database_path().is_file(), "database was created");

    client.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), engine.shutdown_requested())
        .await
        .expect("engine sees the shutdown request");
    drop(client);
    engine.shutdown().await;

    assert!(Client::connect(&pipe_name).await.is_err());
}

#[tokio::test]
async fn clean_up_old_entries_over_ipc() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(
        r"\\.\pipe\2LogIt.test.engine.cleanup.{}",
        std::process::id()
    );
    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings::without_tracking(),
    })
    .expect("engine starts");
    // What an older version of the application tracker stored.
    let source = SourceId::new("windows.apps").unwrap();
    let key = |n| SpanKey::new(source.clone(), n);
    let sink = engine.event_sink();
    sink.emit(ProviderEvent::RegisterSource {
        id: source.clone(),
        kind: SourceKind::LocalObserver,
        display_name: "Windows applications".into(),
    });
    let span = |n, exe: &str, kind, start, end: Option<i64>| {
        let mut s = SpanStart::observed(
            key(n),
            SubjectRef::application(exe, exe).unwrap(),
            kind,
            start,
            60,
        );
        if kind == ActivityKind::AppForeground {
            s.parent = Some(key(n - 1));
        }
        sink.emit(ProviderEvent::SpanStarted(s));
        if let Some(at_ms) = end {
            sink.emit(ProviderEvent::SpanEnded {
                key: key(n),
                at_ms,
                tz_offset_min: 60,
                reason: EndReason::Exited,
            });
        }
    };
    // Used: stays. Switched past: goes with its running time. A host
    // program's running time goes. Still running: stays.
    span(
        1,
        "code.exe",
        ActivityKind::AppRunning,
        1_000,
        Some(100_000),
    );
    span(
        2,
        "code.exe",
        ActivityKind::AppForeground,
        2_000,
        Some(60_000),
    );
    span(
        3,
        "updater.exe",
        ActivityKind::AppRunning,
        1_000,
        Some(100_000),
    );
    span(
        4,
        "updater.exe",
        ActivityKind::AppForeground,
        3_000,
        Some(4_000),
    );
    span(5, "cmd.exe", ActivityKind::AppRunning, 1_000, Some(100_000));
    span(7, "notes.exe", ActivityKind::AppRunning, 1_000, None);
    engine.writer().flush_blocking().unwrap();

    let mut client = Client::connect(&pipe_name).await.unwrap();
    let preview = client.cleanup_preview().await.unwrap();
    assert_eq!(
        (
            preview.entries.app_foreground,
            preview.entries.web_active,
            preview.entries.app_running,
            preview.entries.total
        ),
        (1, 0, 2, 3)
    );
    assert!(preview.db_file_bytes > 0);

    let done = client.cleanup_run().await.unwrap();
    assert_eq!(done.deleted, preview.entries);
    let copy = std::path::PathBuf::from(done.backup_path.unwrap());
    assert_eq!(copy.parent(), paths.database_path().parent());
    let name = copy.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("2logit.db.before-cleanup-"), "{name}");
    let copied = ReadOnlyDatabase::open(&copy).unwrap();
    let spans_in = |db: &ReadOnlyDatabase| -> i64 {
        db.connection()
            .query_row("SELECT count(*) FROM activity_spans", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(spans_in(&copied), 6, "the copy has everything");
    let live = ReadOnlyDatabase::open(&paths.database_path()).unwrap();
    assert_eq!(spans_in(&live), 3);

    // Nothing is left to do, and no second copy is made.
    let again = client.cleanup_preview().await.unwrap();
    assert_eq!(again.entries.total, 0);
    let second = client.cleanup_run().await.unwrap();
    assert_eq!((second.deleted.total, second.backup_path), (0, None));
    drop((client, copied, live));
    engine.shutdown().await;
}

#[tokio::test]
async fn second_engine_on_same_pipe_fails_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.engine2.{}", std::process::id());
    let start = |sub: &str| {
        Engine::start(EngineOptions {
            paths: AppPaths::under_root(tmp.path().join(sub)),
            pipe_name: pipe_name.clone(),
            settings: EngineSettings::without_tracking(),
        })
    };
    let first = start("a").expect("first engine starts");
    assert!(
        matches!(start("b"), Err(EngineError::Ipc(IpcError::PipeInUse))),
        "pipe name is already owned"
    );
    // The pipe is claimed before the database is opened, so the second
    // engine left no trace.
    assert!(
        !AppPaths::under_root(tmp.path().join("b"))
            .database_path()
            .exists(),
        "second engine must not open a database"
    );
    first.shutdown().await;
}

#[tokio::test]
async fn exclusion_and_settings_over_ipc() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.engine4.{}", std::process::id());
    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings::without_tracking(),
    })
    .expect("engine starts");
    let source = SourceId::new("test.observer").unwrap();
    let sink = engine.event_sink();
    sink.emit(ProviderEvent::RegisterSource {
        id: source.clone(),
        kind: SourceKind::LocalObserver,
        display_name: "Test observer".into(),
    });
    sink.emit(ProviderEvent::SpanStarted(SpanStart::observed(
        SpanKey::new(source, 1),
        SubjectRef::application("Code.exe", "Visual Studio Code").unwrap(),
        ActivityKind::AppRunning,
        1_000,
        0,
    )));
    engine.writer().flush_blocking().unwrap();

    let mut client = Client::connect(&pipe_name).await.unwrap();
    let id = client
        .subjects(&SubjectQuery::default())
        .await
        .unwrap()
        .items[0]
        .id;
    let subject = client.set_subject_excluded(id, true).await.unwrap();
    assert!(subject.excluded);
    assert_eq!(subject.canonical_key, "code.exe");
    assert_eq!(
        client
            .subjects(&SubjectQuery::default())
            .await
            .unwrap()
            .total,
        0,
        "hidden unless include_excluded"
    );
    assert!(
        !client
            .set_subject_excluded(id, false)
            .await
            .unwrap()
            .excluded
    );
    assert!(matches!(
        client.set_subject_excluded(999_999, true).await,
        Err(IpcError::Remote {
            code: ErrorCode::NotFound,
            ..
        })
    ));

    let settings = client.settings().await.unwrap();
    assert_eq!(settings.idle_threshold_secs, 300);
    assert_eq!(
        (
            settings.idle_threshold_min_secs,
            settings.idle_threshold_max_secs
        ),
        (60, 3600)
    );
    let changed = client.set_settings(600).await.unwrap();
    assert_eq!(changed.idle_threshold_secs, 600);
    assert_eq!(client.settings().await.unwrap().idle_threshold_secs, 600);
    let text = std::fs::read_to_string(paths.config_path()).unwrap();
    assert!(text.contains("idle_threshold_secs = 600"), "{text}");
    for bad in [59, 3601, 0] {
        assert!(matches!(
            client.set_settings(bad).await,
            Err(IpcError::Remote {
                code: ErrorCode::BadRequest,
                ..
            })
        ));
    }
    assert_eq!(client.settings().await.unwrap().idle_threshold_secs, 600);
    drop(client);
    engine.shutdown().await;
}

#[tokio::test]
async fn engine_records_events_and_serves_them_over_ipc() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.engine3.{}", std::process::id());
    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings::without_tracking(),
    })
    .expect("engine starts");

    let source = SourceId::new("test.observer").unwrap();
    let key = |n| SpanKey::new(source.clone(), n);
    let app = SubjectRef::new(SubjectKind::Application, "code.exe", "Visual Studio Code");
    let sink = engine.event_sink();
    sink.emit(ProviderEvent::RegisterSource {
        id: source.clone(),
        kind: SourceKind::LocalObserver,
        display_name: "Test observer".into(),
    });
    sink.emit(ProviderEvent::SpanStarted(SpanStart::observed(
        key(1),
        app.clone(),
        ActivityKind::AppRunning,
        1_000,
        60,
    )));
    sink.emit(ProviderEvent::SpanStarted(SpanStart::observed(
        key(2),
        app.clone(),
        ActivityKind::AppForeground,
        2_000,
        60,
    )));
    sink.emit(ProviderEvent::SpanEnded {
        key: key(2),
        at_ms: 5_000,
        tz_offset_min: 60,
        reason: EndReason::Exited,
    });
    engine.writer().flush_blocking().unwrap();

    let mut client = Client::connect(&pipe_name).await.unwrap();
    let info = client.db_info().await.unwrap();
    assert_eq!(info.schema_version, 12);
    let rows = |t: &str| info.tables.iter().find(|c| c.table == t).unwrap().rows;
    assert_eq!(rows("activity_spans"), 2);
    assert_eq!(rows("subjects"), 1);

    let devices = client.devices().await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id, info.device_id);
    let sources = client.sources().await.unwrap();
    assert!(sources.iter().any(|s| s.id == "test.observer"));
    assert_eq!(client.categories().await.unwrap().len(), 8);

    let subjects = client.subjects(&SubjectQuery::default()).await.unwrap();
    assert_eq!(subjects.total, 1);
    assert_eq!(subjects.items[0].display_name, "Visual Studio Code");

    let spans = client.spans(&SpanQuery::default()).await.unwrap();
    assert_eq!(spans.total, 2);
    let open = client
        .spans(&SpanQuery {
            status: Some(SpanStatus::Open),
            ..SpanQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(open.total, 1);
    assert_eq!(open.items[0].kind, ActivityKind::AppRunning);

    let closed = spans.items.iter().find(|s| s.end_utc_ms.is_some()).unwrap();
    let detail = client.span(closed.id).await.unwrap();
    assert_eq!(detail.span.end_utc_ms, Some(5_000));
    assert_eq!(detail.subject.canonical_key, "code.exe");
    assert!(matches!(
        client.span(999_999).await,
        Err(IpcError::Remote {
            code: ErrorCode::NotFound,
            ..
        })
    ));

    let totals = client
        .totals(&TotalsQuery {
            from_ms: 0,
            to_ms: 10_000,
            group_by: TotalsGroupBy::Kind,
            limit: 100,
        })
        .await
        .unwrap();
    let total = |m| totals.rows.iter().find(|r| r.metric == m).unwrap().total_ms;
    assert_eq!(
        total(TotalMetric::AppRunning),
        9_000,
        "open span runs to 'now', clipped"
    );
    assert_eq!(total(TotalMetric::AppForeground), 3_000);
    assert_eq!(total(TotalMetric::BackgroundRuntime), 6_000);

    // Invalid parameters are a bad request, not a dropped connection.
    assert!(matches!(
        client
            .spans(&SpanQuery {
                limit: 501,
                ..SpanQuery::default()
            })
            .await,
        Err(IpcError::Remote {
            code: ErrorCode::BadRequest,
            ..
        })
    ));
    client.ping().await.unwrap();
    drop(client);

    let stats = engine.shutdown().await;
    assert_eq!(stats.closed_at_shutdown, 1);
    assert_eq!(stats.events_rejected, 0);

    // The open span was closed at shutdown; nothing is left open.
    let db = ReadOnlyDatabase::open(&paths.database_path()).unwrap();
    let spans = queries::list_spans(db.connection(), &SpanQuery::default()).unwrap();
    assert!(spans.items.iter().all(|s| s.status == SpanStatus::Closed));
    let running = spans
        .items
        .iter()
        .find(|s| s.kind == ActivityKind::AppRunning)
        .unwrap();
    assert_eq!(running.end_reason, Some(EndReason::Shutdown));
    assert!(running.end_utc_ms.unwrap() > 1_000);
}

#[tokio::test]
async fn suspend_closes_spans_once_per_sleep() {
    use twologit_engine::session_end::SystemEvent;
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.engine5.{}", std::process::id());
    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name,
        settings: EngineSettings::without_tracking(),
    })
    .expect("engine starts");
    let source = SourceId::new("test.observer").unwrap();
    let sink = engine.event_sink();
    let open = |n: u64| {
        ProviderEvent::SpanStarted(SpanStart::observed(
            SpanKey::new(source.clone(), n),
            SubjectRef::application("a.exe", "A").unwrap(),
            ActivityKind::AppRunning,
            1_000 * n as i64,
            0,
        ))
    };
    sink.emit(ProviderEvent::RegisterSource {
        id: source.clone(),
        kind: SourceKind::LocalObserver,
        display_name: "Test observer".into(),
    });
    sink.emit(open(1));
    let handler = engine.system_event_handler();
    handler.on_system_event(SystemEvent::Suspend);
    // A span opened after the suspend (as if by a late provider) is not
    // touched by a duplicate suspend notification ...
    sink.emit(open(2));
    handler.on_system_event(SystemEvent::Suspend);
    engine.writer().flush_blocking().unwrap();
    let statuses = || {
        let db = ReadOnlyDatabase::open(&paths.database_path()).unwrap();
        let mut spans = queries::list_spans(db.connection(), &SpanQuery::default())
            .unwrap()
            .items;
        spans.sort_by_key(|s| s.start_utc_ms);
        spans
            .iter()
            .map(|s| (s.status, s.end_reason))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        statuses(),
        [
            (SpanStatus::Closed, Some(EndReason::Sleep)),
            (SpanStatus::Open, None)
        ]
    );
    // ... but the next sleep after a resume is handled again.
    handler.on_system_event(SystemEvent::Resume);
    handler.on_system_event(SystemEvent::Resume);
    handler.on_system_event(SystemEvent::Suspend);
    assert_eq!(
        statuses(),
        [
            (SpanStatus::Closed, Some(EndReason::Sleep)),
            (SpanStatus::Closed, Some(EndReason::Sleep))
        ]
    );
    drop(handler);
    engine.shutdown().await;
}

/// A pause leaves the user's own timers alone, survives a restart of the
/// engine and can be ended.
#[tokio::test]
async fn a_pause_over_ipc_survives_a_restart() {
    use twologit_ipc::model::HistoryEdit;
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.engine.pause.{}", std::process::id());
    let start = || {
        Engine::start(EngineOptions {
            paths: paths.clone(),
            pipe_name: pipe_name.clone(),
            settings: EngineSettings::without_tracking(),
        })
        .expect("engine starts")
    };
    let engine = start();
    let mut client = Client::connect(&pipe_name).await.unwrap();
    assert_eq!(client.status().await.unwrap().paused_until_ms, None);
    client
        .edit_history(HistoryEdit::StartTimer {
            name: "Reading".into(),
        })
        .await
        .unwrap();
    for minutes in [0, 24 * 60 + 1] {
        let refused = client.set_pause(Some(minutes)).await;
        assert!(
            matches!(
                refused,
                Err(IpcError::Remote {
                    code: ErrorCode::BadRequest,
                    ..
                })
            ),
            "{refused:?}"
        );
    }
    let until = client.set_pause(Some(60)).await.unwrap().paused_until_ms;
    assert!(until.is_some());
    assert_eq!(client.status().await.unwrap().paused_until_ms, until);
    let open = SpanQuery {
        status: Some(SpanStatus::Open),
        ..SpanQuery::default()
    };
    assert_eq!(client.spans(&open).await.unwrap().total, 1);
    drop(client);
    engine.shutdown().await;

    let engine = start();
    let mut client = Client::connect(&pipe_name).await.unwrap();
    assert_eq!(client.status().await.unwrap().paused_until_ms, until);
    assert_eq!(client.set_pause(None).await.unwrap().paused_until_ms, None);
    drop(client);
    engine.shutdown().await;

    let engine = start();
    let mut client = Client::connect(&pipe_name).await.unwrap();
    assert_eq!(client.status().await.unwrap().paused_until_ms, None);
    drop(client);
    engine.shutdown().await;
}

#[tokio::test]
async fn history_edits_over_ipc() {
    use twologit_ipc::model::{HistoryEdit, HistoryResult};
    let tmp = tempfile::tempdir().unwrap();
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.history.{}", std::process::id());
    let engine = Engine::start(EngineOptions {
        paths: AppPaths::under_root(tmp.path()),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings::without_tracking(),
    })
    .expect("engine starts");
    let mut client = Client::connect(&pipe_name).await.unwrap();
    let start = HistoryEdit::StartTimer {
        name: "Reading".into(),
    };
    let HistoryResult::Span(timer) = client.edit_history(start.clone()).await.unwrap() else {
        panic!("a span is expected");
    };
    let code = |r: Result<HistoryResult, IpcError>| match r {
        Err(IpcError::Remote { code, .. }) => code,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(code(client.edit_history(start).await), ErrorCode::Conflict);
    let span_id = timer.span.id;
    client
        .edit_history(HistoryEdit::StopTimer { span_id })
        .await
        .unwrap();
    let hide = HistoryEdit::SetHidden {
        span_id,
        hidden: true,
    };
    client.edit_history(hide).await.unwrap();
    let query = SpanQuery {
        search: Some("read".into()),
        ..SpanQuery::default()
    };
    assert_eq!(client.spans(&query).await.unwrap().total, 1);
    let shown = SpanQuery {
        shown_only: true,
        ..query
    };
    assert_eq!(client.spans(&shown).await.unwrap().total, 0);
    let gone = HistoryEdit::RestoreTimes { span_id: 999 };
    assert_eq!(code(client.edit_history(gone).await), ErrorCode::NotFound);
    let empty = HistoryEdit::StartTimer { name: " ".into() };
    assert_eq!(
        code(client.edit_history(empty).await),
        ErrorCode::BadRequest
    );
    drop(client);
    engine.shutdown().await;
}

#[tokio::test]
async fn merges_and_the_media_library_over_ipc() {
    use twologit_ipc::model::{HistoryEdit, HistoryResult, MediaLibraryQuery};
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.engine.merge.{}", std::process::id());
    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings::without_tracking(),
    })
    .expect("engine starts");
    let source = SourceId::new("test.observer").unwrap();
    let sink = engine.event_sink();
    sink.emit(ProviderEvent::RegisterSource {
        id: source.clone(),
        kind: SourceKind::LocalObserver,
        display_name: "Test observer".into(),
    });
    for (n, key) in [(1, "film"), (2, "film|2001")] {
        let film = SubjectRef::new(SubjectKind::Movie, key, key);
        sink.emit(ProviderEvent::SpanStarted(SpanStart::observed(
            SpanKey::new(source.clone(), n),
            film,
            ActivityKind::MediaPlayback,
            n as i64 * 10_000,
            0,
        )));
        sink.emit(ProviderEvent::SpanEnded {
            key: SpanKey::new(source.clone(), n),
            at_ms: n as i64 * 10_000 + 5_000,
            tz_offset_min: 0,
            reason: EndReason::Paused,
        });
    }
    engine.writer().flush_blocking().unwrap();

    let mut client = Client::connect(&pipe_name).await.unwrap();
    let library = client
        .list_media(&MediaLibraryQuery::default())
        .await
        .unwrap();
    assert_eq!(library.total, 2);
    let (a, b) = (library.items[0].subject_id, library.items[1].subject_id);
    let merged = client
        .edit_history(HistoryEdit::Merge {
            subject_id: b,
            into_subject_id: a,
        })
        .await
        .unwrap();
    let HistoryResult::Subject(target) = merged else {
        panic!("{merged:?}")
    };
    assert_eq!((target.id, target.merged_count), (a, 1));
    let library = client
        .list_media(&MediaLibraryQuery::default())
        .await
        .unwrap();
    assert_eq!(library.total, 1);
    assert_eq!(library.items[0].total_ms, 10_000);
    assert_eq!(library.items[0].merged_count, 1);
    let subjects = client.subjects(&SubjectQuery::default()).await.unwrap();
    assert_eq!(subjects.total, 1);
    // No chains: the merged entry is no target.
    assert!(matches!(
        client
            .edit_history(HistoryEdit::Merge {
                subject_id: a,
                into_subject_id: b,
            })
            .await,
        Err(IpcError::Remote {
            code: ErrorCode::BadRequest,
            ..
        })
    ));
    client
        .edit_history(HistoryEdit::Separate { subject_id: b })
        .await
        .unwrap();
    assert_eq!(
        client
            .list_media(&MediaLibraryQuery::default())
            .await
            .unwrap()
            .total,
        2
    );
    assert!(matches!(
        client
            .list_media(&MediaLibraryQuery {
                limit: 0,
                ..MediaLibraryQuery::default()
            })
            .await,
        Err(IpcError::Remote {
            code: ErrorCode::BadRequest,
            ..
        })
    ));
    drop(client);
    engine.shutdown().await;
}
