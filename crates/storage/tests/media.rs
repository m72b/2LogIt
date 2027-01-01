//! The media views: daily rows per show / movie / video / artist and the
//! sessions underneath.

use twologit_core::query::{
    ActivityDailyQuery, ActivityDailyView, MediaDailyQuery, MediaSessionsQuery, MediaType,
    SpanQuery, TotalsGroupBy, TotalsQuery,
};
use twologit_core::{
    ActivityKind, EndReason, MetaKey, ProviderMetadata, SourceId, SourceKind, SpanKey, SpanStart,
    SubjectKind, SubjectRef,
};
use twologit_storage::{Database, Error, edits, media_queries, queries, spans};

const DAY: i64 = 86_400_000;
const H: i64 = 3_600_000;
const M: i64 = 60_000;
/// 2026-11-27 00:00 UTC.
const D0: i64 = 20_784 * DAY;
const NOW: i64 = D0 + 2 * DAY;

struct Db {
    _dir: tempfile::TempDir,
    db: Database,
    next: u64,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("2logit.db")).unwrap();
        for id in ["windows.media", "windows.media.players"] {
            spans::ensure_source(
                db.connection(),
                &SourceId::new(id).unwrap(),
                SourceKind::LocalObserver,
                id,
            )
            .unwrap();
        }
        Self {
            _dir: dir,
            db,
            next: 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn play(
        &mut self,
        source: &str,
        subject: &SubjectRef,
        start: i64,
        end: Option<i64>,
        tz: i16,
        app: &str,
        meta: &[(MetaKey, u64)],
    ) -> i64 {
        self.next += 1;
        let mut metadata = ProviderMetadata::new()
            .with(MetaKey::MediaApp, app)
            .unwrap();
        for (k, v) in meta {
            metadata.insert(*k, *v).unwrap();
        }
        let mut s = SpanStart::observed(
            SpanKey::new(SourceId::new(source).unwrap(), self.next),
            subject.clone(),
            ActivityKind::MediaPlayback,
            start,
            tz,
        );
        s.metadata = Some(metadata);
        let conn = self.db.connection();
        let subject_id = spans::resolve_subject(conn, subject, NOW).unwrap();
        let device = self.db.device_id().to_owned();
        let id = spans::insert_open_span(conn, &s, subject_id, &device, None, NOW).unwrap();
        if let Some(end) = end {
            spans::close_span(conn, id, end, tz, EndReason::Paused, NOW).unwrap();
        }
        id
    }

    fn id(&self, kind: &str, key: &str) -> i64 {
        self.db
            .connection()
            .query_row(
                "SELECT id FROM subjects WHERE kind = ?1 AND canonical_key = ?2",
                [kind, key],
                |r| r.get(0),
            )
            .unwrap()
    }
}

fn show() -> SubjectRef {
    SubjectRef::new(SubjectKind::TvShow, "test show", "Test Show")
}

fn episode(e: u32) -> SubjectRef {
    SubjectRef::new(
        SubjectKind::TvEpisode,
        format!("test show|s01e{e:02}"),
        format!("Test Show S01E{e:02}"),
    )
    .with_parent(show())
}

fn track(title: &str) -> SubjectRef {
    SubjectRef::new(
        SubjectKind::MusicTrack,
        format!("band|{}", title.to_lowercase()),
        format!("Band - {title}"),
    )
    .with_parent(SubjectRef::new(SubjectKind::Artist, "band", "Band"))
}

fn daily(db: &Db, from: i64, to: i64, types: &[MediaType]) -> twologit_core::query::MediaDaily {
    media_queries::media_daily(
        db.db.connection(),
        &MediaDailyQuery {
            service: None,
            from_ms: from,
            to_ms: to,
            subject_id: None,
            media_types: types.to_vec(),
        },
        NOW,
    )
    .unwrap()
}

#[test]
fn spans_name_the_show_of_an_episode() {
    let mut db = Db::new();
    let app = "mpc-be64.exe";
    let file = [
        (MetaKey::MediaLengthMs, 1_500_000),
        (MetaKey::EpisodeNumber, 1),
        (MetaKey::EpisodeEndNumber, 2),
    ];
    db.play(
        "windows.media",
        &episode(1),
        D0,
        Some(D0 + M),
        0,
        app,
        &file,
    );
    db.play(
        "windows.media",
        &track("Song"),
        D0 + H,
        Some(D0 + H + M),
        0,
        app,
        &[],
    );
    let show_id = db.id("tv_show", "test show");
    let records = queries::list_spans(db.db.connection(), &SpanQuery::default()).unwrap();
    assert_eq!(records.items.len(), 2);
    for span in &records.items {
        let expected = if span.effective_subject_kind == SubjectKind::TvEpisode {
            (Some("Test Show"), Some(show_id))
        } else {
            (None, None)
        };
        assert_eq!((span.show_name.as_deref(), span.show_subject_id), expected);
        let expected = expected.1.map(|_| (1_500_000, 2)).unzip();
        assert_eq!((span.episode_length_ms, span.episode_count), expected);
    }
}

#[test]
fn episodes_group_by_show_and_sources_merge() {
    let mut db = Db::new();
    let ep1 = episode(1);
    let ep2 = episode(2);
    // Episode 1 seen by the media controls and by the player's command line
    // (overlapping); episode 2 later the same day.
    db.play(
        "windows.media",
        &ep1,
        D0 + 10 * H,
        Some(D0 + 10 * H + 30 * M),
        0,
        "mpc-be64.exe",
        &[(MetaKey::SeasonNumber, 1), (MetaKey::EpisodeNumber, 1)],
    );
    db.play(
        "windows.media.players",
        &ep1,
        D0 + 10 * H + 10 * M,
        Some(D0 + 10 * H + 40 * M),
        0,
        "mpc-be64.exe",
        &[],
    );
    db.play(
        "windows.media.players",
        &ep2,
        D0 + 12 * H,
        Some(D0 + 12 * H + 30 * M),
        0,
        "vlc.exe",
        &[(MetaKey::EpisodeNumber, 2)],
    );
    let d = daily(&db, D0, D0 + DAY, &[]);
    assert_eq!(d.rows.len(), 1, "{:?}", d.rows);
    let row = &d.rows[0];
    assert_eq!(row.local_date, "2026-11-27");
    assert_eq!(row.media_type, MediaType::Show);
    assert_eq!(row.subject_kind, SubjectKind::TvShow);
    assert_eq!(row.subject_id, db.id("tv_show", "test show"));
    assert_eq!(row.name, "Test Show");
    assert_eq!(row.total_ms, 70 * M, "union: 40 + 30 minutes");
    assert_eq!(row.session_count, 2);
    assert_eq!(row.item_count, 2);
    assert_eq!(row.sources, ["windows.media", "windows.media.players"]);
    assert_eq!(row.apps, ["mpc-be64.exe", "vlc.exe"]);

    // Sessions underneath the show, newest first, with season / episode.
    let page = media_queries::media_sessions(
        db.db.connection(),
        &MediaSessionsQuery {
            service: None,
            subject_id: row.subject_id,
            from_ms: D0,
            to_ms: D0 + DAY,
            limit: 2,
            offset: 0,
        },
        NOW,
    )
    .unwrap();
    assert_eq!(page.total, 2, "episode 1, seen by two sources, is one play");
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].item_name, "Test Show S01E02");
    assert_eq!(page.items[0].episode, Some(2));
    assert_eq!(page.items[0].media_app.as_deref(), Some("vlc.exe"));
    assert_eq!(page.items[0].duration_ms, 30 * M);
    assert_eq!(page.items[0].end_reason, Some(EndReason::Paused));
    assert_eq!(page.items[1].group_name, "Test Show");
    // One item only.
    let page = media_queries::media_sessions(
        db.db.connection(),
        &MediaSessionsQuery {
            service: None,
            subject_id: db.id("tv_episode", "test show|s01e01"),
            from_ms: D0,
            to_ms: D0 + DAY,
            limit: 100,
            offset: 0,
        },
        NOW,
    )
    .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].item_kind, SubjectKind::TvEpisode);
    assert_eq!(page.items[0].season, Some(1));
    assert_eq!(page.items[0].duration_ms, 40 * M, "union of both");
}

#[test]
fn local_days_types_exclusion_and_open_spans() {
    let mut db = Db::new();
    // 23:30 local (UTC+1) = 22:30 UTC, 1 h: split over two local days.
    db.play(
        "windows.media",
        &track("Song"),
        D0 + 22 * H + 30 * M,
        Some(D0 + 23 * H + 30 * M),
        60,
        "spotify.exe",
        &[],
    );
    let video = SubjectRef::new(SubjectKind::Video, "clip", "Clip");
    // Open (still playing): counts up to now.
    db.play(
        "windows.media",
        &video,
        NOW - 10 * M,
        None,
        0,
        "chrome.exe",
        &[],
    );
    let movie = SubjectRef::new(SubjectKind::Movie, "some movie|2019", "Some Movie (2019)");
    db.play(
        "windows.media.players",
        &movie,
        D0 + H,
        Some(D0 + 3 * H),
        0,
        "vlc.exe",
        &[(MetaKey::ReleaseYear, 2019)],
    );

    let d = daily(&db, D0, NOW + H, &[]);
    let music: Vec<_> = d
        .rows
        .iter()
        .filter(|r| r.media_type == MediaType::Music)
        .collect();
    assert_eq!(music.len(), 2, "split at local midnight");
    assert_eq!(music.iter().map(|r| r.total_ms).sum::<i64>(), H);
    assert!(
        music
            .iter()
            .all(|r| r.name == "Band" && r.subject_kind == SubjectKind::Artist)
    );
    let clip = d
        .rows
        .iter()
        .find(|r| r.media_type == MediaType::Video)
        .unwrap();
    assert_eq!(clip.total_ms, 10 * M, "open span up to now");
    assert_eq!(d.rows[0].local_date, "2026-11-28", "newest day first");
    assert_eq!(d.rows.last().unwrap().local_date, "2026-11-27");

    // Filter: only shows and movies (hides online video and music).
    let d = daily(&db, D0, NOW + H, &[MediaType::Show, MediaType::Movie]);
    assert_eq!(d.rows.len(), 1);
    assert_eq!(d.rows[0].media_type, MediaType::Movie);
    assert_eq!(d.rows[0].total_ms, 2 * H);

    // Excluding the artist hides its tracks; excluding the movie hides it.
    let artist = db.id("artist", "band");
    edits::set_subject_excluded(db.db.connection_mut(), artist, true, NOW).unwrap();
    let movie_id = db.id("movie", "some movie|2019");
    edits::set_subject_excluded(db.db.connection_mut(), movie_id, true, NOW).unwrap();
    let d = daily(&db, D0, NOW + H, &[]);
    assert_eq!(d.rows.len(), 1);
    assert_eq!(d.rows[0].media_type, MediaType::Video);
    for group_by in [TotalsGroupBy::Kind, TotalsGroupBy::Subject] {
        let report = queries::report_totals(
            db.db.connection(),
            &TotalsQuery {
                from_ms: D0,
                to_ms: NOW,
                group_by,
                limit: 500,
            },
            NOW,
        )
        .unwrap();
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].total_ms, 10 * M);
    }
    let days = queries::activity_daily(
        db.db.connection(),
        &ActivityDailyQuery {
            day_boundaries_ms: vec![D0, D0 + DAY, NOW],
            view: ActivityDailyView::Report,
        },
        NOW,
    )
    .unwrap();
    assert_eq!(days, [0, 10 * M]);
    let records = queries::list_spans(
        db.db.connection(),
        &SpanQuery {
            kind: Some(ActivityKind::MediaPlayback),
            ..Default::default()
        },
    )
    .unwrap();
    let mut tracks = records
        .items
        .iter()
        .filter(|span| span.effective_subject_kind == SubjectKind::MusicTrack)
        .peekable();
    assert!(tracks.peek().is_some());
    assert!(tracks.all(|span| !span.excluded && span.parent_subject_excluded == Some(true)));
    assert!(
        records
            .items
            .iter()
            .any(|span| span.effective_subject_kind == SubjectKind::Video
                && span.parent_subject_excluded == Some(false))
    );
    // One group only.
    let d = media_queries::media_daily(
        db.db.connection(),
        &MediaDailyQuery {
            service: None,
            from_ms: D0,
            to_ms: NOW + H,
            subject_id: Some(movie_id),
            media_types: vec![],
        },
        NOW,
    )
    .unwrap();
    assert!(d.rows.is_empty(), "excluded");
}

#[test]
fn ranges_are_validated() {
    let db = Db::new();
    for (from, to) in [(i64::MIN, i64::MAX), (0, i64::MAX), (10, 5), (0, 401 * DAY)] {
        let r = media_queries::media_daily(
            db.db.connection(),
            &MediaDailyQuery {
                service: None,
                from_ms: from,
                to_ms: to,
                subject_id: None,
                media_types: vec![],
            },
            NOW,
        );
        assert!(matches!(r, Err(Error::Invalid(_))), "{from} {to}: {r:?}");
        let r = media_queries::media_sessions(
            db.db.connection(),
            &MediaSessionsQuery {
                service: None,
                subject_id: 1,
                from_ms: from,
                to_ms: to,
                limit: 10,
                offset: 0,
            },
            NOW,
        );
        assert!(matches!(r, Err(Error::Invalid(_))), "{from} {to}");
    }
    let r = media_queries::media_sessions(
        db.db.connection(),
        &MediaSessionsQuery {
            service: None,
            subject_id: 1,
            from_ms: 0,
            to_ms: DAY,
            limit: 0,
            offset: 0,
        },
        NOW,
    );
    assert!(matches!(r, Err(Error::Invalid(_))));
    assert!(daily(&db, D0, D0 + DAY, &[]).rows.is_empty());
    // media_types: duplicates are fine, more than four entries are not.
    assert!(
        daily(&db, D0, D0 + DAY, &[MediaType::Show, MediaType::Show])
            .rows
            .is_empty()
    );
    let r = media_queries::media_daily(
        db.db.connection(),
        &MediaDailyQuery {
            service: None,
            from_ms: D0,
            to_ms: D0 + DAY,
            subject_id: None,
            media_types: vec![MediaType::Show; 7],
        },
        NOW,
    );
    assert!(matches!(r, Err(Error::Invalid(_))), "{r:?}");
}
