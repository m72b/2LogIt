//! Media servers (Feature 7b): rows and encrypted tokens, the Cinemeta
//! cache, and the history mirror (window, live overlap, guard, accept,
//! idempotence), plus the services / devices in the media views.

use twologit_core::query::{HistoryAvailability, MediaDailyQuery, MediaServerKind};
use twologit_core::{
    ActivityKind, Confidence, EndReason, MetaKey, ProviderMetadata, SourceId, SourceKind, SpanKey,
    SpanStart, SubjectKind, SubjectRef, TrackingMethod,
};
use twologit_storage::imports::MirrorItem;
use twologit_storage::media_servers::{self as store, HistorySync};
use twologit_storage::{Database, Error, edits, media_queries, spans};

const DAY: i64 = 86_400_000;
const M: i64 = 60_000;
/// 2026-11-27 00:00 UTC.
const D0: i64 = 20_784 * DAY;
const NOW: i64 = D0 + 2 * DAY;

fn db() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("2logit.db")).unwrap();
    (dir, db)
}

fn episode(n: u32) -> SubjectRef {
    SubjectRef::new(
        SubjectKind::TvEpisode,
        format!("show|s01e{n:02}"),
        format!("Show S01E{n:02}"),
    )
    .with_parent(SubjectRef::new(SubjectKind::TvShow, "show", "Show"))
}

fn play(id: &str, n: u32, start: i64) -> MirrorItem {
    MirrorItem {
        external_id: id.into(),
        subject: std::sync::Arc::new(episode(n)),
        kind: ActivityKind::MediaPlayback,
        start_ms: start,
        end_ms: start + 20 * M,
        start_tz_offset_min: 60,
        end_tz_offset_min: 60,
        tracking: TrackingMethod::ImportedEstimated,
        confidence: Confidence::Estimated,
        metadata: Some(std::sync::Arc::new(
            ProviderMetadata::new()
                .with(MetaKey::MediaDevice, "TV (Jellyfin Android TV)")
                .unwrap(),
        )),
    }
}

fn sync(id: i64, items: Vec<MirrorItem>, accept: bool) -> HistorySync {
    HistorySync {
        kind: MediaServerKind::Jellyfin,
        server_id: id,
        display_name: "Home".into(),
        items,
        fingerprint: Some("server-a".into()),
        invalid: 0,
        accept,
    }
}

#[test]
fn servers_tokens_and_title_cache() {
    let (_d, mut db) = db();
    let c = db.connection();
    let id = store::add_server(
        c,
        MediaServerKind::Jellyfin,
        " Home ",
        "http://192.168.1.5:8096",
        NOW,
    )
    .unwrap();
    let row = store::get_server(c, id).unwrap().unwrap();
    assert_eq!(row.display_name, "Home");
    assert!(row.enabled && !row.has_secret);
    assert_eq!(row.status, "signed_out");
    assert_eq!(row.history, HistoryAvailability::Unknown);
    for bad in ["ftp://x", "http://a.b/?token=1", "http://u@a.b"] {
        assert!(
            store::add_server(c, MediaServerKind::Plex, "x", bad, NOW).is_err(),
            "{bad}"
        );
    }
    assert!(
        store::add_server(c, MediaServerKind::Plex, "https://evil", "https://a.b", NOW).is_err()
    );
    let blob = vec![7u8; 64];
    let row = store::set_signed_in(db.connection_mut(), id, "abc", "me", &blob, NOW).unwrap();
    assert!(row.has_secret);
    assert_eq!(row.user_name.as_deref(), Some("me"));
    let c = db.connection();
    assert_eq!(store::load_secret(c, id).unwrap(), Some(blob.clone()));
    // Another account on the same server is refused (playback would mix).
    assert!(matches!(
        store::set_signed_in(db.connection_mut(), id, "other", "x", &blob, NOW),
        Err(Error::Conflict(_))
    ));
    let c = db.connection();
    store::set_auth_failed(c, id, NOW).unwrap();
    let row = store::get_server(c, id).unwrap().unwrap();
    assert!(!row.has_secret && row.status == "auth_failed");
    assert_eq!(store::load_secret(c, id).unwrap(), None, "token forgotten");
    store::set_history(
        c,
        id,
        HistoryAvailability::Unavailable,
        Some("no plugin"),
        NOW,
    )
    .unwrap();
    store::set_enabled(c, id, false, NOW).unwrap();
    let row = store::get_server(c, id).unwrap().unwrap();
    assert!(!row.enabled);
    assert_eq!(row.history_message.as_deref(), Some("no plugin"));
    assert!(matches!(
        store::set_enabled(c, 999, true, NOW),
        Err(Error::NotFound(_))
    ));
    // The client id is stable.
    let a = store::client_id(c).unwrap();
    assert_eq!(a.len(), 32);
    assert_eq!(store::client_id(c).unwrap(), a);
    // Cinemeta cache, including "not found".
    store::put_title(
        c,
        "tt0111161",
        false,
        Some("The Shawshank Redemption"),
        Some(1994),
        NOW,
    )
    .unwrap();
    store::put_title(c, "tt0000001", true, None, None, NOW).unwrap();
    assert_eq!(
        store::get_title(c, "tt0111161").unwrap(),
        Some((Some("The Shawshank Redemption".into()), Some(1994), NOW))
    );
    assert_eq!(
        store::get_title(c, "tt0000001").unwrap(),
        Some((None, None, NOW))
    );
    assert!(store::put_title(c, "nm123", false, None, None, NOW).is_err());
    assert!(store::put_title(c, "tt1", false, Some("http://x.y/z"), None, NOW).is_err());
    // Ids are never reused: a new server never inherits old sources.
    assert!(store::remove_server(db.connection_mut(), id).unwrap());
    assert!(!store::remove_server(db.connection_mut(), id).unwrap());
    let c = db.connection();
    let next =
        store::add_server(c, MediaServerKind::Plex, "P", "https://plex.example", NOW).unwrap();
    assert!(next > id);
    assert_eq!(store::list_servers(c).unwrap().len(), 1);
    // The secrets table never holds plain text from us (the engine stores
    // DPAPI blobs); a too-small blob is refused.
    assert!(store::set_signed_in(db.connection_mut(), next, "1", "p", &[1, 2], NOW).is_err());
}

#[test]
fn history_mirror_window_live_overlap_guard_and_accept() {
    let (_d, mut db) = db();
    let id = store::add_server(
        db.connection(),
        MediaServerKind::Jellyfin,
        "Home",
        "http://10.0.0.2:8096",
        NOW,
    )
    .unwrap();
    // A live span of episode 3 recorded by the same server.
    let live = SourceId::new(store::live_source_id(MediaServerKind::Jellyfin, id)).unwrap();
    spans::ensure_source(db.connection(), &live, SourceKind::LocalObserver, "Home").unwrap();
    let subject_id = spans::resolve_subject(db.connection(), &episode(3), NOW).unwrap();
    let device = db.device_id().to_owned();
    let start = SpanStart::observed(
        SpanKey::new(live, 1),
        episode(3),
        ActivityKind::MediaPlayback,
        D0 + 100 * M,
        60,
    );
    let span =
        spans::insert_open_span(db.connection(), &start, subject_id, &device, None, NOW).unwrap();
    spans::close_span(
        db.connection(),
        span,
        D0 + 130 * M,
        60,
        EndReason::Stopped,
        NOW,
    )
    .unwrap();

    let items = vec![
        play("jf:1", 1, D0),
        play("jf:2", 2, D0 + 30 * M),
        // Overlaps the live span of the same episode: not imported.
        play("jf:3", 3, D0 + 105 * M),
        play("jf:4", 4, D0 + 200 * M),
        play("jf:5", 5, D0 + 300 * M),
    ];
    let out = store::apply_history_sync(db.connection_mut(), &sync(id, items.clone(), false), NOW)
        .unwrap();
    assert_eq!(out.guarded, None);
    assert_eq!(
        (
            out.counts.last_inserted,
            out.counts.last_skipped_live,
            out.counts.imported
        ),
        (4, 1, 4)
    );
    // Idempotent.
    let out = store::apply_history_sync(db.connection_mut(), &sync(id, items.clone(), false), NOW)
        .unwrap();
    assert_eq!((out.counts.last_inserted, out.counts.last_hidden), (0, 0));
    // The server pruned its oldest play (jf:1) and the user deleted jf:4:
    // only jf:4 is hidden (jf:1 lies before the oldest play it returns).
    let pruned: Vec<MirrorItem> = items
        .iter()
        .filter(|i| i.external_id != "jf:1" && i.external_id != "jf:4")
        .cloned()
        .collect();
    let out = store::apply_history_sync(db.connection_mut(), &sync(id, pruned.clone(), false), NOW)
        .unwrap();
    assert_eq!(
        (
            out.counts.last_hidden,
            out.counts.imported,
            out.counts.hidden
        ),
        (1, 3, 1)
    );
    // The user excludes jf:2 themselves; it stays excluded when the server
    // drops and returns it.
    let jf2: i64 = db
        .connection()
        .query_row(
            "SELECT id FROM activity_spans WHERE external_id = 'jf:2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    edits::set_span_excluded_on(db.connection(), jf2, true, Some("mine"), None, NOW).unwrap();
    // An empty history while plays were imported: held back.
    let out =
        store::apply_history_sync(db.connection_mut(), &sync(id, vec![], false), NOW).unwrap();
    assert!(out.guarded.as_deref().unwrap().contains("no play history"));
    assert_eq!(out.state.status, "guard");
    assert_eq!(out.counts.imported, 3, "nothing changed");
    // Another server answers at that address: held back too.
    let mut other = sync(id, pruned.clone(), false);
    other.fingerprint = Some("server-b".into());
    let out = store::apply_history_sync(db.connection_mut(), &other, NOW).unwrap();
    assert!(out.guarded.as_deref().unwrap().contains("different server"));
    // Accepted: applied once, the new identity remembered.
    other.accept = true;
    let out = store::apply_history_sync(db.connection_mut(), &other, NOW).unwrap();
    assert_eq!(out.guarded, None);
    assert_eq!(out.state.fingerprint.as_deref(), Some("server-b"));
    let state = store::history_state(db.connection(), MediaServerKind::Jellyfin, id)
        .unwrap()
        .unwrap();
    assert_eq!(state.status, "ok");
    assert_eq!(store::counts_from_state(&state).imported, 3);
    // jf:4 comes back: shown again; jf:2 (excluded by the user) untouched.
    let out = store::apply_history_sync(
        db.connection_mut(),
        &{
            let mut s = sync(id, items.clone(), false);
            s.fingerprint = Some("server-b".into());
            s
        },
        NOW,
    )
    .unwrap();
    assert_eq!(out.counts.last_unhidden, 1);
    assert!(
        edits::span_correction(db.connection(), jf2)
            .unwrap()
            .excluded
    );
    // An unknown identity this time keeps the one seen before.
    let mut unknown = sync(id, items.clone(), false);
    unknown.fingerprint = None;
    let out = store::apply_history_sync(db.connection_mut(), &unknown, NOW).unwrap();
    assert_eq!(out.state.fingerprint.as_deref(), Some("server-b"));
    // Failures are recorded without touching the plays.
    let state =
        store::record_history_failure(db.connection(), MediaServerKind::Jellyfin, id, "boom", NOW)
            .unwrap();
    assert_eq!(
        (state.status.as_str(), state.last_error.as_deref()),
        ("error", Some("boom"))
    );
    // A sync still running when the server is removed writes nothing.
    assert!(store::remove_server(db.connection_mut(), id).unwrap());
    assert!(matches!(
        store::apply_history_sync(db.connection_mut(), &sync(id, items.clone(), false), NOW),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        store::record_history_failure(db.connection(), MediaServerKind::Jellyfin, id, "x", NOW),
        Err(Error::NotFound(_))
    ));
    assert!(
        store::history_state(db.connection(), MediaServerKind::Jellyfin, id)
            .unwrap()
            .is_none(),
        "no sync state recreated"
    );
}

#[test]
fn media_views_show_services_and_devices() {
    let (_d, mut db) = db();
    let id = store::add_server(
        db.connection(),
        MediaServerKind::Jellyfin,
        "Home",
        "http://10.0.0.2:8096",
        NOW,
    )
    .unwrap();
    store::apply_history_sync(
        db.connection_mut(),
        &sync(id, vec![play("jf:1", 1, D0 + 600 * M)], false),
        NOW,
    )
    .unwrap();
    // The same episode also seen on this PC (Windows media controls),
    // overlapping by 10 minutes: counted once.
    let source = SourceId::new("windows.media").unwrap();
    spans::ensure_source(db.connection(), &source, SourceKind::LocalObserver, "x").unwrap();
    let subject_id = spans::resolve_subject(db.connection(), &episode(1), NOW).unwrap();
    let device = db.device_id().to_owned();
    let mut start = SpanStart::observed(
        SpanKey::new(source, 1),
        episode(1),
        ActivityKind::MediaPlayback,
        D0 + 610 * M,
        60,
    );
    start.metadata = Some(
        ProviderMetadata::new()
            .with(MetaKey::MediaApp, "plex.exe")
            .unwrap(),
    );
    let span =
        spans::insert_open_span(db.connection(), &start, subject_id, &device, None, NOW).unwrap();
    spans::close_span(
        db.connection(),
        span,
        D0 + 640 * M,
        60,
        EndReason::Stopped,
        NOW,
    )
    .unwrap();
    let daily = media_queries::media_daily(
        db.connection(),
        &MediaDailyQuery {
            service: None,
            from_ms: D0,
            to_ms: D0 + DAY,
            subject_id: None,
            media_types: vec![],
        },
        NOW,
    )
    .unwrap();
    assert_eq!(daily.rows.len(), 1);
    let row = &daily.rows[0];
    assert_eq!(row.total_ms, 40 * M, "union of 600..620 and 610..640");
    assert_eq!(row.services, ["jellyfin", "windows"]);
    assert_eq!(row.devices, ["TV (Jellyfin Android TV)"]);
    let filtered = media_queries::media_daily(
        db.connection(),
        &MediaDailyQuery {
            service: Some("jellyfin".into()),
            from_ms: D0,
            to_ms: D0 + DAY,
            subject_id: None,
            media_types: vec![],
        },
        NOW,
    )
    .unwrap();
    assert_eq!(filtered.rows[0].total_ms, 20 * M);
    assert_eq!(filtered.rows[0].services, ["jellyfin"]);
    let sessions = media_queries::media_sessions(
        db.connection(),
        &twologit_core::query::MediaSessionsQuery {
            service: None,
            subject_id: row.subject_id,
            from_ms: D0,
            to_ms: D0 + DAY,
            limit: 10,
            offset: 0,
        },
        NOW,
    )
    .unwrap();
    let imported = sessions
        .items
        .iter()
        .find(|s| s.service == "jellyfin")
        .unwrap();
    assert_eq!(imported.device.as_deref(), Some("TV (Jellyfin Android TV)"));
    assert_eq!(imported.source_id, format!("jellyfin.{id}.history"));
    assert_eq!(imported.confidence, Confidence::Estimated);
    let local = sessions
        .items
        .iter()
        .find(|s| s.service == "windows")
        .unwrap();
    assert_eq!(local.device, None);
    let filtered = media_queries::media_sessions(
        db.connection(),
        &twologit_core::query::MediaSessionsQuery {
            service: Some("jellyfin".into()),
            subject_id: row.subject_id,
            from_ms: D0,
            to_ms: D0 + DAY,
            limit: 1,
            offset: 0,
        },
        NOW,
    )
    .unwrap();
    assert_eq!(filtered.total, 1);
    assert_eq!(filtered.items[0].span_id, imported.span_id);
}
