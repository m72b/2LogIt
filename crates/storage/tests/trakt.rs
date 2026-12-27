use std::sync::Arc;

use twologit_core::query::MediaDailyQuery;
use twologit_core::{
    ActivityKind, Confidence, EndReason, SourceId, SourceKind, SpanKey, SpanStart, SubjectKind,
    SubjectRef, TrackingMethod,
};
use twologit_storage::imports::MirrorItem;
use twologit_storage::{Database, media_queries, spans, trakt};

const MINUTE: i64 = 60_000;
const NOW: i64 = 1_800_000_000_000;

fn movie() -> SubjectRef {
    SubjectRef::new(SubjectKind::Movie, "example movie|2026", "Example Movie")
}

fn watch(id: &str, start_ms: i64) -> MirrorItem {
    MirrorItem {
        external_id: id.into(),
        subject: Arc::new(movie()),
        kind: ActivityKind::MediaPlayback,
        start_ms,
        end_ms: start_ms + 100 * MINUTE,
        start_tz_offset_min: 0,
        end_tz_offset_min: 0,
        tracking: TrackingMethod::ImportedEstimated,
        confidence: Confidence::Estimated,
        metadata: None,
    }
}

fn record_playback(db: &Database, movie: SubjectRef, start_ms: i64, duration: i64) {
    let conn = db.connection();
    let source = SourceId::new("windows.media").unwrap();
    spans::ensure_source(conn, &source, SourceKind::LocalObserver, "This PC").unwrap();
    let subject = spans::resolve_subject(conn, &movie, NOW).unwrap();
    let start = SpanStart::observed(
        SpanKey::new(source, 1),
        movie,
        ActivityKind::MediaPlayback,
        start_ms,
        0,
    );
    let id = spans::insert_open_span(conn, &start, subject, db.device_id(), None, NOW).unwrap();
    spans::close_span(conn, id, start_ms + duration, 0, EndReason::Stopped, NOW).unwrap();
}

fn media_counts(db: &Database) -> (u64, i64) {
    let result = media_queries::media_daily(
        db.connection(),
        &MediaDailyQuery {
            from_ms: NOW - 86_400_000,
            to_ms: NOW,
            subject_id: None,
            media_types: vec![],
            service: None,
        },
        NOW,
    )
    .unwrap();
    (
        result.rows.iter().map(|row| row.session_count).sum(),
        result.rows.iter().map(|row| row.total_ms).sum(),
    )
}

#[test]
fn direct_playback_wins_in_either_ingestion_order() {
    for direct_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(&dir.path().join("trakt.db")).unwrap();
        trakt::save_account(db.connection(), "test-client", &[1; 64]).unwrap();
        let start = NOW - 220 * MINUTE;
        if direct_first {
            record_playback(&db, movie(), start + 15 * MINUTE, 70 * MINUTE);
        }

        let estimated = watch("trakt:1", start);
        assert_eq!(
            trakt::apply_history(db.connection_mut(), std::slice::from_ref(&estimated), NOW)
                .unwrap(),
            1
        );
        let repeat = watch("trakt:2", start + 105 * MINUTE);
        if !direct_first {
            assert_eq!(media_counts(&db), (1, 100 * MINUTE));
            record_playback(&db, movie(), start + 15 * MINUTE, 70 * MINUTE);
        }
        assert_eq!(media_counts(&db), (1, 70 * MINUTE));
        assert_eq!(
            trakt::apply_history(db.connection_mut(), &[estimated, repeat], NOW).unwrap(),
            1
        );
        assert_eq!(media_counts(&db), (2, 170 * MINUTE));
        let flags: (bool, bool) = db
            .connection()
            .query_row(
                "SELECT excluded, span_excluded FROM activity_effective WHERE external_id = 'trakt:1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(flags, (true, false));
    }
}

#[test]
fn an_unversioned_movie_matches_but_a_movie_with_a_different_year_does_not() {
    for (direct_key, expected) in [
        ("example movie", (1, 70 * MINUTE)),
        ("example movie|1990", (2, 170 * MINUTE)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(&dir.path().join("trakt.db")).unwrap();
        trakt::save_account(db.connection(), "test-client", &[1; 64]).unwrap();
        let start = NOW - 220 * MINUTE;
        record_playback(
            &db,
            SubjectRef::new(SubjectKind::Movie, direct_key, "Example Movie"),
            start + 15 * MINUTE,
            70 * MINUTE,
        );
        trakt::apply_history(db.connection_mut(), &[watch("trakt:1", start)], NOW).unwrap();
        assert_eq!(media_counts(&db), expected);
    }
}

#[test]
fn refreshing_credentials_preserves_the_sync_position_and_disconnect_clears_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("trakt.db")).unwrap();
    let conn = db.connection();
    trakt::save_account(conn, "test-client", &[1; 64]).unwrap();
    trakt::finish_sync(conn, NOW).unwrap();
    trakt::save_account(conn, "test-client", &[2; 64]).unwrap();
    let account = trakt::account(conn).unwrap().unwrap();
    assert_eq!(account.last_sync_utc_ms, Some(NOW));
    assert_eq!(account.protected, vec![2; 64]);
    trakt::clear_account(conn).unwrap();
    assert!(trakt::account(conn).unwrap().is_none());
}
