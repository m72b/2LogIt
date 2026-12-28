//! Media tracking through a real engine and the real client: fake media
//! sessions (no real players or browsers), status, settings switched live,
//! the daily view and the sessions underneath.

use std::time::Duration;

use twologit_core::query::{MediaDailyQuery, MediaSessionsQuery, MediaSettings, MediaType};
use twologit_core::{
    ActivityKind, AppPaths, EndReason, MetaKey, ProviderEvent, ProviderMetadata, SourceId,
    SourceKind, SpanKey, SpanStart, SubjectKind, SubjectRef,
};
use twologit_engine::media::classify::{ReportedType, SessionMedia};
use twologit_engine::media::tracker::{PlayStatus, SessionInfo};
use twologit_engine::{Engine, EngineOptions, EngineSettings, FakeSessions, MediaBackend};
use twologit_ipc::{Client, ErrorCode, IpcError};

const M: i64 = 60_000;

fn clip(status: PlayStatus) -> SessionInfo {
    SessionInfo {
        id: 1,
        app_id: "Chrome".into(),
        status,
        media: SessionMedia {
            title: "Holiday Clip".into(),
            reported: ReportedType::Music,
            ..SessionMedia::default()
        },
    }
}

async fn wait_for(
    client: &mut Client,
    what: &str,
    ok: impl Fn(&twologit_core::query::MediaStatus) -> bool,
) {
    for _ in 0..100 {
        let s = client.media_status().await.unwrap();
        if ok(&s) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("media status never showed: {what}");
}

#[tokio::test]
async fn media_status_settings_and_views_over_ipc() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.media.{}", std::process::id());
    let fake = FakeSessions::new();
    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings {
            media_backend: Some(MediaBackend::Fake(fake.clone())),
            ..EngineSettings::without_tracking()
        },
    })
    .expect("engine starts");
    let mut client = Client::connect(&pipe_name).await.unwrap();

    wait_for(&mut client, "listening", |s| {
        s.running && s.media_controls_active
    })
    .await;
    let settings = client.media_settings().await.unwrap();
    assert_eq!(
        settings,
        MediaSettings {
            media_controls: true,
            local_players: true,
            mpc_web: false,
            mpc_web_port: 13579,
            song_covers: Some(true),
        }
    );

    // A browser starts playing: seen at once (not stored before 30 s).
    fake.set(vec![clip(PlayStatus::Playing)]);
    wait_for(&mut client, "the clip playing", |s| {
        s.now_playing.len() == 1 && s.now_playing[0].playing
    })
    .await;
    let s = client.media_status().await.unwrap();
    let np = &s.now_playing[0];
    assert_eq!(np.name, "Holiday Clip");
    assert_eq!(
        np.media_type,
        MediaType::Video,
        "browsers' Music type is not trusted"
    );
    assert_eq!(np.app.as_deref(), Some("chrome.exe"));
    assert!(!np.counted);
    assert_eq!(s.media_sessions, 1);
    fake.set(vec![clip(PlayStatus::Paused)]);
    wait_for(&mut client, "the clip paused", |s| {
        s.now_playing.len() == 1 && !s.now_playing[0].playing
    })
    .await;

    // Settings: validated, written to config.toml, applied live.
    match client
        .set_media_settings(MediaSettings {
            mpc_web_port: 80,
            ..settings.clone()
        })
        .await
    {
        Err(IpcError::Remote { code, .. }) => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("{other:?}"),
    }
    let off = client
        .set_media_settings(MediaSettings {
            media_controls: false,
            mpc_web: true,
            mpc_web_port: 8090,
            ..settings.clone()
        })
        .await
        .unwrap();
    assert!(!off.media_controls && off.mpc_web);
    let text = std::fs::read_to_string(paths.config_path()).unwrap();
    assert!(text.contains("media_controls = false"), "{text}");
    assert!(text.contains("mpc_web_port = 8090"), "{text}");
    wait_for(&mut client, "media controls off", |s| {
        !s.media_controls_active && s.now_playing.is_empty()
    })
    .await;
    assert_eq!(client.media_settings().await.unwrap(), off);
    // On again, but Windows refuses: the error is shown.
    fake.fail_start("no media controls here");
    client.set_media_settings(settings.clone()).await.unwrap();
    wait_for(&mut client, "the start error", |s| {
        s.media_controls_error.as_deref() == Some("no media controls here")
    })
    .await;

    // The views over spans as the provider stores them.
    let now = twologit_storage::clock::system_now_ms();
    // A UTC offset that makes it midday, so the span never crosses midnight.
    let tz = i16::try_from(12 * 60 - now.rem_euclid(86_400_000) / M).unwrap();
    let source = SourceId::new("windows.media.players").unwrap();
    let sink = engine.event_sink();
    sink.emit(ProviderEvent::RegisterSource {
        id: source.clone(),
        kind: SourceKind::LocalObserver,
        display_name: "Local video players".into(),
    });
    let episode = SubjectRef::new(SubjectKind::TvEpisode, "show|s01e01", "Show S01E01")
        .with_parent(SubjectRef::new(SubjectKind::TvShow, "show", "Show"));
    let mut start = SpanStart::observed(
        SpanKey::new(source.clone(), 1),
        episode,
        ActivityKind::MediaPlayback,
        now - 50 * M,
        tz,
    );
    start.metadata = Some(
        ProviderMetadata::new()
            .with(MetaKey::MediaApp, "vlc.exe")
            .unwrap()
            .with(MetaKey::EpisodeNumber, 1u64)
            .unwrap(),
    );
    sink.emit(ProviderEvent::SpanStarted(start));
    sink.emit(ProviderEvent::SpanEnded {
        key: SpanKey::new(source, 1),
        at_ms: now - 20 * M,
        tz_offset_min: tz,
        reason: EndReason::Exited,
    });
    engine.writer().flush_blocking().unwrap();
    let daily = client
        .media_daily(&MediaDailyQuery {
            service: None,
            from_ms: now - 2 * 86_400_000,
            to_ms: now,
            subject_id: None,
            media_types: vec![MediaType::Show],
        })
        .await
        .unwrap();
    assert_eq!(daily.rows.len(), 1);
    let row = &daily.rows[0];
    assert_eq!((row.name.as_str(), row.total_ms), ("Show", 30 * M));
    assert_eq!(row.apps, ["vlc.exe"]);
    let sessions = client
        .media_sessions(&MediaSessionsQuery {
            service: None,
            subject_id: row.subject_id,
            from_ms: now - 86_400_000,
            to_ms: now,
            limit: 10,
            offset: 0,
        })
        .await
        .unwrap();
    assert_eq!(sessions.total, 1);
    assert_eq!(sessions.items[0].episode, Some(1));
    assert_eq!(sessions.items[0].end_reason, Some(EndReason::Exited));
    match client
        .media_daily(&MediaDailyQuery {
            service: None,
            from_ms: i64::MIN,
            to_ms: i64::MAX,
            subject_id: None,
            media_types: vec![],
        })
        .await
    {
        Err(IpcError::Remote { code, .. }) => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("{other:?}"),
    }

    // Excluding the browser application over IPC stops its media at once.
    let apps_source = SourceId::new("test.apps").unwrap();
    sink.emit(ProviderEvent::RegisterSource {
        id: apps_source.clone(),
        kind: SourceKind::LocalObserver,
        display_name: "Test".into(),
    });
    sink.emit(ProviderEvent::SpanStarted(SpanStart::observed(
        SpanKey::new(apps_source, 1),
        SubjectRef::application("chrome.exe", "Google Chrome").unwrap(),
        ActivityKind::AppRunning,
        now - M,
        0,
    )));
    engine.writer().flush_blocking().unwrap();
    let chrome = client
        .subjects(&twologit_ipc::model::SubjectQuery {
            search: Some("chrome.exe".into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .items
        .remove(0);
    client.set_subject_excluded(chrome.id, true).await.unwrap();
    // Media controls on again (the armed start failure was used up above).
    client
        .set_media_settings(MediaSettings {
            media_controls: false,
            ..settings.clone()
        })
        .await
        .unwrap();
    client.set_media_settings(settings.clone()).await.unwrap();
    wait_for(&mut client, "media controls active again", |s| {
        s.media_controls_active
    })
    .await;
    fake.set(vec![clip(PlayStatus::Playing)]);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = client.media_status().await.unwrap();
    assert_eq!(s.media_sessions, 1);
    assert!(
        s.now_playing.is_empty(),
        "excluded app: {:?}",
        s.now_playing
    );
    client.set_subject_excluded(chrome.id, false).await.unwrap();
    wait_for(&mut client, "included again", |s| s.now_playing.len() == 1).await;

    client.shutdown().await.unwrap();
    engine.shutdown().await;
}

#[tokio::test]
async fn no_media_provider_without_a_backend() {
    let tmp = tempfile::tempdir().unwrap();
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.media-off.{}", std::process::id());
    let engine = Engine::start(EngineOptions {
        paths: AppPaths::under_root(tmp.path()),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings::without_tracking(),
    })
    .unwrap();
    let mut client = Client::connect(&pipe_name).await.unwrap();
    let s = client.media_status().await.unwrap();
    assert!(!s.running && !s.media_controls_active);
    assert_eq!(client.status().await.unwrap().provider_count, 0);
    client.shutdown().await.unwrap();
    engine.shutdown().await;
}

#[tokio::test]
async fn media_controls_that_fail_at_start_are_tried_again() {
    let tmp = tempfile::tempdir().unwrap();
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.media-retry.{}", std::process::id());
    let fake = FakeSessions::new();
    // Windows does not answer the first time (seen right after sign-in).
    fake.fail_start("Windows media controls did not answer");
    let engine = Engine::start(EngineOptions {
        paths: AppPaths::under_root(tmp.path()),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings {
            media_backend: Some(MediaBackend::Fake(fake.clone())),
            ..EngineSettings::without_tracking()
        },
    })
    .unwrap();
    let mut client = Client::connect(&pipe_name).await.unwrap();
    wait_for(&mut client, "the start error", |s| {
        s.media_controls_error.is_some() && !s.media_controls_active
    })
    .await;
    // Tried again after 2 s, without any setting change.
    for _ in 0..200 {
        if client.media_status().await.unwrap().media_controls_active {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let s = client.media_status().await.unwrap();
    assert!(
        s.media_controls_active && s.media_controls_error.is_none(),
        "{s:?}"
    );
    // Sessions that were already there are read once it listens.
    fake.set(vec![clip(PlayStatus::Playing)]);
    wait_for(&mut client, "the clip", |s| s.now_playing.len() == 1).await;
    client.shutdown().await.unwrap();
    engine.shutdown().await;
}

#[tokio::test]
async fn a_session_listed_late_or_subscribed_late_is_still_seen_and_the_looks_stop() {
    let tmp = tempfile::tempdir().unwrap();
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.media-late.{}", std::process::id());
    let fake = FakeSessions::new();
    let engine = Engine::start(EngineOptions {
        paths: AppPaths::under_root(tmp.path()),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings {
            media_backend: Some(MediaBackend::Fake(fake.clone())),
            ..EngineSettings::without_tracking()
        },
    })
    .unwrap();
    let mut client = Client::connect(&pipe_name).await.unwrap();
    wait_for(&mut client, "listening", |s| s.media_controls_active).await;
    // Announced, but listed only on the second look (the +1 s follow-up).
    fake.unlisted_for(1, 1);
    fake.set(vec![clip(PlayStatus::Playing)]);
    let started = std::time::Instant::now();
    for _ in 0..100 {
        if client.media_status().await.unwrap().now_playing.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(client.media_status().await.unwrap().now_playing.len(), 1);
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "seen at the follow-up look"
    );
    // A second session whose subscription fails once: the retry finds it.
    let mut other = clip(PlayStatus::Playing);
    other.id = 2;
    other.media.title = "Other Clip".into();
    fake.subscription_fails(2, 1);
    fake.set(vec![clip(PlayStatus::Playing), other]);
    wait_for(&mut client, "both sessions", |s| s.now_playing.len() == 2).await;
    // The follow-ups end by themselves: no more looks without news.
    tokio::time::sleep(Duration::from_millis(5_500)).await;
    let looks = fake.looks();
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(fake.looks(), looks, "no timer left once idle");
    client.shutdown().await.unwrap();
    engine.shutdown().await;
}
