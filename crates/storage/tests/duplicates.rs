//! Doubles are hidden and short breaks joined (ADR 0013).

use rusqlite::Connection;
use twologit_core::query::{
    HistoryEdit, MediaDailyQuery, MediaLevel, MediaLibraryQuery, MediaSessionsQuery, MediaSort,
};
use twologit_core::{
    ActivityKind, EndReason, ImportedSpan, MetaKey, ProviderMetadata, SourceId, SourceKind,
    SpanKey, SpanStart, SubjectKind, SubjectRef,
};
use twologit_storage::{Database, duplicates, history, media_queries, spans};

const S: i64 = 1_000;
const M: i64 = 60 * S;
const H: i64 = 60 * M;
/// 2026-11-27 00:00 UTC.
const D0: i64 = 20_784 * 24 * H;
const NOW: i64 = D0 + 48 * H;

struct Db {
    _dir: tempfile::TempDir,
    db: Database,
    next: u64,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("2logit.db")).unwrap();
        for id in ["windows.media", "windows.apps", "stremio", "gamelobby"] {
            let source = SourceId::new(id).unwrap();
            spans::ensure_source(db.connection(), &source, SourceKind::LocalObserver, id).unwrap();
        }
        Self {
            _dir: dir,
            db,
            next: 0,
        }
    }

    fn conn(&mut self) -> &mut Connection {
        self.db.connection_mut()
    }

    /// A finished span; returns (span, subject).
    fn add(
        &mut self,
        (source, kind): (&str, ActivityKind),
        subject: &SubjectRef,
        app: Option<&str>,
        (start, end): (i64, i64),
        reason: EndReason,
    ) -> (i64, i64) {
        self.next += 1;
        let key = SpanKey::new(SourceId::new(source).unwrap(), self.next);
        let mut s = SpanStart::observed(key, subject.clone(), kind, D0 + start, 0);
        if let Some(app) = app {
            let mut meta = ProviderMetadata::new();
            meta.insert(MetaKey::MediaApp, app).unwrap();
            s.metadata = Some(meta);
        }
        let conn = self.db.connection();
        let subject_id = spans::resolve_subject(conn, subject, NOW).unwrap();
        let device = self.db.device_id().to_owned();
        let id = spans::insert_open_span(conn, &s, subject_id, &device, None, NOW).unwrap();
        spans::close_span(conn, id, D0 + end, 0, reason, NOW).unwrap();
        (id, subject_id)
    }

    fn media(&mut self, source: &str, subject: &SubjectRef, at: (i64, i64)) -> (i64, i64) {
        let app = (source == "windows.media").then_some("stremio-shell-ng.exe");
        let kind = ActivityKind::MediaPlayback;
        self.add((source, kind), subject, app, at, EndReason::Paused)
    }

    fn app(&mut self, exe: &str, run: (i64, i64), front: (i64, i64)) -> [i64; 2] {
        let subject = SubjectRef::new(SubjectKind::Application, exe, exe);
        let apps = "windows.apps";
        [
            (ActivityKind::AppRunning, run),
            (ActivityKind::AppForeground, front),
        ]
        .map(|(kind, at)| {
            self.add((apps, kind), &subject, None, at, EndReason::Exited)
                .0
        })
    }

    fn game(&mut self, (start, end): (i64, i64)) {
        self.next += 1;
        let subject = SubjectRef::new(SubjectKind::Game, "steam:1", "Yakuza 5 Remastered");
        let conn = self.db.connection();
        let subject_id = spans::resolve_subject(conn, &subject, NOW).unwrap();
        let span = ImportedSpan {
            source: SourceId::new("gamelobby").unwrap(),
            external_id: self.next.to_string(),
            subject,
            kind: ActivityKind::GameSession,
            start_ms: D0 + start,
            end_ms: D0 + end,
            start_tz_offset_min: 0,
            end_tz_offset_min: 0,
            tracking: twologit_core::TrackingMethod::ImportedExact,
            confidence: twologit_core::Confidence::Exact,
            device: twologit_core::DeviceHint::Local,
            metadata: None,
        };
        let device = self.db.device_id().to_owned();
        assert!(spans::insert_imported_span(conn, &span, subject_id, &device, NOW).unwrap());
    }

    fn hidden(&mut self) -> Vec<i64> {
        let mut stmt = self
            .conn()
            .prepare("SELECT id FROM activity_effective WHERE excluded = 1 ORDER BY id")
            .unwrap();
        let ids = stmt.query_map([], |r| r.get(0)).unwrap();
        ids.map(Result::unwrap).collect()
    }

    fn sessions(&mut self, subject_id: i64) -> Vec<(i64, i64, i64, String)> {
        let q = MediaSessionsQuery {
            subject_id,
            service: None,
            from_ms: D0,
            to_ms: NOW,
            limit: 100,
            offset: 0,
        };
        let page = media_queries::media_sessions(self.conn(), &q, NOW).unwrap();
        assert_eq!(page.total, page.items.len() as u64);
        page.items
            .into_iter()
            .map(|s| {
                (
                    s.start_utc_ms - D0,
                    s.end_utc_ms.unwrap() - D0,
                    s.duration_ms,
                    s.service,
                )
            })
            .collect()
    }

    /// (sessions, plays, time) of the library row, and sessions of the day.
    fn counts(&mut self, subject_id: i64) -> (u64, u64, i64, u64) {
        let q = MediaLibraryQuery {
            media_types: vec![],
            level: MediaLevel::Item,
            group_subject_id: None,
            search: None,
            status: None,
            sort: MediaSort::Time,
            limit: 100,
            offset: 0,
        };
        let page = media_queries::list_media(self.conn(), &q, NOW).unwrap();
        let row = page
            .items
            .into_iter()
            .find(|r| r.subject_id == subject_id)
            .unwrap();
        let q = MediaDailyQuery {
            from_ms: D0,
            to_ms: NOW,
            subject_id: Some(subject_id),
            media_types: vec![],
            service: None,
        };
        let days = media_queries::media_daily(self.conn(), &q, NOW).unwrap();
        let daily = days.rows.iter().map(|r| r.session_count).sum();
        (row.session_count, row.play_count, row.total_ms, daily)
    }
}

fn movie() -> SubjectRef {
    SubjectRef::new(SubjectKind::Movie, "everything|2022", "Everything (2022)")
}

fn video() -> SubjectRef {
    SubjectRef::new(SubjectKind::Video, "everything", "Everything")
}

fn song() -> SubjectRef {
    SubjectRef::new(SubjectKind::MusicTrack, "a|song", "A - Song")
}

#[test]
fn stremio_seen_twice_is_hidden_once_and_stays_shown_if_the_user_wants() {
    let mut db = Db::new();
    db.media("stremio", &movie(), (0, 12 * M));
    let (as_video, _) = db.media("windows.media", &video(), (S, 12 * M + S));
    let (as_song, _) = db.media("windows.media", &song(), (2 * M, 3 * M));
    // Half an hour later without the add-on: the only record of it.
    db.media("windows.media", &video(), (40 * M, 50 * M));
    // Barely touching is not the same playback.
    db.media("windows.media", &video(), (11 * M, 14 * M));
    // Another app at the same time is something else.
    db.add(
        ("windows.media", ActivityKind::MediaPlayback),
        &song(),
        Some("spotify.exe"),
        (4 * M, 7 * M),
        EndReason::Stopped,
    );
    assert_eq!(duplicates::hide_stremio_doubles(db.conn(), NOW).unwrap(), 2);
    assert_eq!(db.hidden(), [as_video, as_song]);
    assert_eq!(duplicates::hide_stremio_doubles(db.conn(), NOW).unwrap(), 0);
    let show = HistoryEdit::SetHidden {
        span_id: as_video,
        hidden: false,
    };
    history::apply(db.conn(), &show, NOW, |_| 0).unwrap();
    assert_eq!(duplicates::hide_stremio_doubles(db.conn(), NOW).unwrap(), 0);
    assert_eq!(db.hidden(), [as_song], "shown again by the user");
}

#[test]
fn a_gamelobbies_game_is_not_also_an_application() {
    let mut db = Db::new();
    db.game((0, 2 * H));
    let game = db.app("yakuza5.exe", (0, 2 * H + S), (M, 90 * M));
    // Ran along with it, but hardly in front.
    db.app("trainer.exe", (S, 2 * H), (0, 30 * S));
    // In front longer, but never a game.
    db.app("steam.exe", (0, 2 * H), (0, 100 * M));
    // Open before and after.
    db.app("notes.exe", (-H, 3 * H), (0, 110 * M));
    // The same program without a GameLobbies session.
    db.app("yakuza5.exe", (5 * H, 6 * H), (5 * H, 6 * H));
    let may_be_game = |exe: &str| exe != "steam.exe";
    let hide =
        |db: &mut Db| duplicates::hide_game_applications(db.conn(), NOW, may_be_game).unwrap();
    assert_eq!(hide(&mut db), 2);
    assert_eq!(db.hidden(), game);
    assert_eq!(hide(&mut db), 0, "the next sync hides nothing more");
    for span_id in game {
        let show = HistoryEdit::SetHidden {
            span_id,
            hidden: false,
        };
        history::apply(db.conn(), &show, NOW, |_| 0).unwrap();
    }
    assert_eq!(hide(&mut db), 0, "shown again by the user");
    assert!(db.hidden().is_empty());
}

#[test]
fn breaks_under_five_minutes_are_one_play() {
    let mut db = Db::new();
    let (_, id) = db.media("stremio", &movie(), (0, 12 * M));
    db.media("stremio", &movie(), (12 * M + 14 * S, 13 * M));
    db.media("stremio", &movie(), (18 * M - S, 20 * M));
    // Exactly five minutes: a new play, however short.
    db.media("stremio", &movie(), (25 * M, 25 * M + 3 * S));
    let played = 12 * M + 46 * S + 2 * M + S;
    assert_eq!(
        db.sessions(id),
        [
            (25 * M, 25 * M + 3 * S, 3 * S, "stremio".to_owned()),
            (0, 20 * M, played, "stremio".to_owned()),
        ]
    );
    assert_eq!(db.counts(id), (2, 2, played + 3 * S, 2));
}

#[test]
fn a_song_played_again_is_a_new_play_but_a_paused_one_is_not() {
    let mut db = Db::new();
    let mut play = |at, reason| {
        let media = ("windows.media", ActivityKind::MediaPlayback);
        db.add(media, &song(), Some("spotify.exe"), at, reason).1
    };
    play((0, M), EndReason::Paused);
    play((2 * M, 4 * M), EndReason::Superseded);
    let id = play((4 * M, 7 * M), EndReason::Stopped);
    let got = db.sessions(id);
    assert_eq!(
        got.iter().map(|s| (s.0, s.1, s.2)).collect::<Vec<_>>(),
        [(4 * M, 7 * M, 3 * M), (0, 4 * M, 3 * M)]
    );
    assert_eq!(db.counts(id).1, 2);
}
