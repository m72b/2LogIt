//! Game state (candidates, answers, links) and the game views.

use rusqlite::Connection;
use twologit_core::query::{
    CandidateAnswer, CandidateStatus, GameQuery, GameSignal, GamesDailyQuery,
};
use twologit_core::{
    ActivityKind, Confidence, DeviceHint, EndReason, ImportedSpan, SourceId, SourceKind, SpanKey,
    SpanStart, SubjectKind, SubjectRef, TrackingMethod,
};
use twologit_storage::games::{self, GameRef, NewCandidate};
use twologit_storage::{Database, game_queries, queries, spans};

const DAY: i64 = 86_400_000;
const H: i64 = 3_600_000;
const M: i64 = 60_000;
/// 2026-11-27 00:00 UTC.
const D0: i64 = 20_784 * DAY;
const NOW: i64 = D0 + 30 * DAY;

struct Db {
    _dir: tempfile::TempDir,
    db: Database,
    next: u64,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("2logit.db")).unwrap();
        for (id, kind) in [
            ("windows.apps", SourceKind::LocalObserver),
            ("gamelobby", SourceKind::ExternalImport),
        ] {
            spans::ensure_source(db.connection(), &SourceId::new(id).unwrap(), kind, id).unwrap();
        }
        Self {
            _dir: dir,
            db,
            next: 0,
        }
    }

    fn conn(&self) -> &Connection {
        self.db.connection()
    }

    fn conn_mut(&mut self) -> &mut Connection {
        self.db.connection_mut()
    }

    /// An observed span (engine), closed unless `end` is None.
    fn observed(
        &mut self,
        subject: &SubjectRef,
        kind: ActivityKind,
        start: i64,
        end: Option<i64>,
        tz: i16,
    ) -> i64 {
        self.next += 1;
        let source = SourceId::new("windows.apps").unwrap();
        let start = SpanStart::observed(
            SpanKey::new(source, self.next),
            subject.clone(),
            kind,
            start,
            tz,
        );
        let conn = self.db.connection();
        let subject_id = spans::resolve_subject(conn, subject, NOW).unwrap();
        let device = self.db.device_id().to_owned();
        let id = spans::insert_open_span(conn, &start, subject_id, &device, None, NOW).unwrap();
        if let Some(end) = end {
            spans::close_span(conn, id, end, tz, EndReason::Exited, NOW).unwrap();
        }
        id
    }

    fn imported(&mut self, subject: &SubjectRef, start: i64, end: i64, tz: i16) -> i64 {
        self.next += 1;
        let conn = self.db.connection();
        let subject_id = spans::resolve_subject(conn, subject, NOW).unwrap();
        let span = ImportedSpan {
            source: SourceId::new("gamelobby").unwrap(),
            external_id: format!("{}:{start}:{end}", self.next),
            subject: subject.clone(),
            kind: ActivityKind::GameSession,
            start_ms: start,
            end_ms: end,
            start_tz_offset_min: tz,
            end_tz_offset_min: tz,
            tracking: TrackingMethod::ImportedExact,
            confidence: Confidence::Exact,
            device: DeviceHint::Local,
            metadata: None,
        };
        let device = self.db.device_id().to_owned();
        assert!(spans::insert_imported_span(conn, &span, subject_id, &device, NOW).unwrap());
        conn.last_insert_rowid()
    }

    fn subject_id(&self, kind: &str, key: &str) -> i64 {
        self.conn()
            .query_row(
                "SELECT id FROM subjects WHERE kind = ?1 AND canonical_key = ?2",
                [kind, key],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.conn().query_row(sql, [], |r| r.get(0)).unwrap()
    }
}

fn game_ref(key: &str, name: &str) -> GameRef {
    GameRef {
        canonical_key: key.into(),
        name: name.into(),
    }
}

fn gl_game(key: &str, name: &str) -> SubjectRef {
    SubjectRef::new(SubjectKind::Game, key, name).with_category_hint("games")
}

fn new_candidate(exe: &str) -> NewCandidate {
    NewCandidate {
        exe_key: exe.into(),
        exe_name: exe.to_uppercase(),
        suggested_name: Some("Suggested".into()),
        signal: GameSignal::GameFolder,
        game: game_ref(&games::engine_game_key(exe), "Suggested"),
        first_seen_utc_ms: D0,
    }
}

/// A candidate with one finished and one open provisional session.
fn candidate_with_sessions(db: &mut Db, exe: &str) -> i64 {
    let id = games::create_candidate(db.conn_mut(), &new_candidate(exe))
        .unwrap()
        .unwrap();
    let provisional = game_ref(&games::engine_game_key(exe), "Suggested").subject_ref();
    db.observed(
        &provisional,
        ActivityKind::GameSession,
        D0 + 10 * H,
        Some(D0 + 11 * H),
        60,
    );
    id
}

#[test]
fn a_candidate_is_created_once_and_hidden_while_pending() {
    let mut db = Db::new();
    let id = candidate_with_sessions(&mut db, "hades.exe");
    assert!(
        games::create_candidate(db.conn_mut(), &new_candidate("hades.exe"))
            .unwrap()
            .is_none()
    );
    let pending = game_queries::list_candidates(db.conn(), NOW).unwrap();
    assert_eq!(pending.len(), 1);
    let c = &pending[0];
    assert_eq!(
        (c.id, c.exe_name.as_str(), c.status),
        (id, "HADES.EXE", CandidateStatus::Pending)
    );
    assert_eq!(c.suggested_name.as_deref(), Some("Suggested"));
    assert_eq!((c.provisional_ms, c.provisional_sessions), (H, 1));
    // Hidden from every total and from the games list.
    let totals = queries::totals(
        db.conn(),
        &twologit_core::query::TotalsQuery {
            from_ms: D0,
            to_ms: NOW,
            group_by: twologit_core::query::TotalsGroupBy::Kind,
            limit: 10,
        },
        NOW,
    )
    .unwrap();
    assert!(totals.rows.is_empty(), "{totals:?}");
    assert_eq!(
        game_queries::list_games(db.conn(), &GameQuery::default(), NOW)
            .unwrap()
            .total,
        0
    );
    let state = games::games_state(db.conn()).unwrap();
    assert_eq!(state.pending.len(), 1);
    assert_eq!(state.asked, ["hades.exe"]);
}

#[test]
fn yes_a_game_counts_the_provisional_time_under_the_given_name() {
    let mut db = Db::new();
    let id = candidate_with_sessions(&mut db, "hades.exe");
    let change = games::answer_candidate(
        db.conn_mut(),
        id,
        &CandidateAnswer::Game {
            name: "Hades II".into(),
        },
        NOW,
    )
    .unwrap();
    assert_eq!(change.exe_key, "hades.exe");
    assert_eq!(change.link, Some(game_ref("exe:hades.exe", "Suggested")));
    let page = game_queries::list_games(db.conn(), &GameQuery::default(), NOW).unwrap();
    assert_eq!(page.total, 1);
    let g = &page.items[0];
    assert_eq!(
        (g.name.as_str(), g.total_ms, g.session_count),
        ("Hades II", H, 1)
    );
    assert_eq!(g.executables, ["hades.exe"]);
    assert_eq!(g.sources, ["windows.apps"]);
    // Answered twice: conflict.
    assert!(matches!(
        games::answer_candidate(db.conn_mut(), id, &CandidateAnswer::NotGame, NOW),
        Err(twologit_storage::Error::Conflict(_))
    ));
    // Bad names are refused.
    let id2 = candidate_with_sessions(&mut db, "x.exe");
    for bad in ["", "   ", r"C:\Games\x"] {
        assert!(matches!(
            games::answer_candidate(
                db.conn_mut(),
                id2,
                &CandidateAnswer::Game { name: bad.into() },
                NOW
            ),
            Err(twologit_storage::Error::Invalid(_))
        ));
    }
    assert!(matches!(
        games::answer_candidate(db.conn_mut(), 999, &CandidateAnswer::NotGame, NOW),
        Err(twologit_storage::Error::NotFound(_))
    ));
}

#[test]
fn not_a_game_hides_the_provisional_time_for_good() {
    let mut db = Db::new();
    let id = candidate_with_sessions(&mut db, "tool.exe");
    // A second provisional session still open while answering.
    let provisional = game_ref("exe:tool.exe", "Suggested").subject_ref();
    let open = db.observed(
        &provisional,
        ActivityKind::GameSession,
        D0 + 20 * H,
        None,
        60,
    );
    games::answer_candidate(db.conn_mut(), id, &CandidateAnswer::NotGame, NOW).unwrap();
    assert_eq!(
        db.count("SELECT count(*) FROM span_corrections WHERE excluded = 1"),
        1,
        "the finished one"
    );
    // The tracker ends the open one, then reconciles.
    spans::close_span(db.conn(), open, D0 + 21 * H, 60, EndReason::UserEdit, NOW).unwrap();
    assert_eq!(
        games::reconcile_candidate(db.conn_mut(), "tool.exe", NOW).unwrap(),
        1
    );
    assert_eq!(
        games::reconcile_candidate(db.conn_mut(), "tool.exe", NOW).unwrap(),
        0,
        "idempotent"
    );
    assert_eq!(
        db.count("SELECT count(*) FROM activity_spans"),
        2,
        "originals kept"
    );
    assert_eq!(db.count("SELECT count(*) FROM correction_history"), 2);
    // Even marking it as a game later keeps that time hidden.
    let app = SubjectRef::application("tool.exe", "Tool").unwrap();
    db.observed(&app, ActivityKind::AppRunning, D0, Some(D0 + H), 60);
    let app_id = db.subject_id("application", "tool.exe");
    let (change, game_id) =
        games::mark_as_game(db.conn_mut(), app_id, Some("My Tool"), NOW).unwrap();
    assert_eq!(change.link.as_ref().unwrap().canonical_key, "exe:tool.exe");
    let page = game_queries::list_games(db.conn(), &GameQuery::default(), NOW).unwrap();
    let g = page.items.iter().find(|g| g.subject_id == game_id).unwrap();
    assert_eq!((g.name.as_str(), g.total_ms), ("My Tool", 0));
    assert!(
        game_queries::list_candidates(db.conn(), NOW)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn same_as_links_the_executable_and_reattributes_its_sessions() {
    let mut db = Db::new();
    let portal = gl_game("steam:620", "Portal 2");
    db.imported(&portal, D0 + H, D0 + 2 * H, 60);
    let target = db.subject_id("game", "steam:620");
    let id = candidate_with_sessions(&mut db, "portal2.exe");
    // Not a candidate's own subject, not a pending candidate.
    let own = db.subject_id("game", "exe:portal2.exe");
    assert!(matches!(
        games::answer_candidate(
            db.conn_mut(),
            id,
            &CandidateAnswer::SameAs {
                game_subject_id: own
            },
            NOW
        ),
        Err(twologit_storage::Error::Invalid(_))
    ));
    let change = games::answer_candidate(
        db.conn_mut(),
        id,
        &CandidateAnswer::SameAs {
            game_subject_id: target,
        },
        NOW,
    )
    .unwrap();
    assert_eq!(change.link, Some(game_ref("steam:620", "Portal 2")));
    // The provisional session now counts for Portal 2; its original row
    // still names the provisional subject.
    let page = game_queries::list_games(db.conn(), &GameQuery::default(), NOW).unwrap();
    assert_eq!(page.total, 1);
    let g = &page.items[0];
    assert_eq!(
        (g.subject_id, g.total_ms, g.session_count),
        (target, 2 * H, 2)
    );
    assert_eq!(g.sources, ["gamelobby", "windows.apps"]);
    assert_eq!(g.executables, ["portal2.exe"]);
    assert_eq!(
        db.count(&format!(
            "SELECT count(*) FROM activity_spans WHERE subject_id = {own}"
        )),
        1
    );
    let state = games::games_state(db.conn()).unwrap();
    assert_eq!(
        state.links,
        [("portal2.exe".to_owned(), game_ref("steam:620", "Portal 2"))]
    );
    assert!(state.pending.is_empty());
}

#[test]
fn mark_and_unmark() {
    let mut db = Db::new();
    let app = SubjectRef::application("celeste.exe", "Celeste").unwrap();
    db.observed(&app, ActivityKind::AppRunning, D0, Some(D0 + H), 60);
    let app_id = db.subject_id("application", "celeste.exe");
    let (change, game_id) = games::mark_as_game(db.conn_mut(), app_id, None, NOW).unwrap();
    assert_eq!(change.link, Some(game_ref("exe:celeste.exe", "Celeste")));
    // Marking again is idempotent (and can rename).
    let (_, again) =
        games::mark_as_game(db.conn_mut(), app_id, Some("Celeste Classic"), NOW).unwrap();
    assert_eq!(again, game_id);
    assert_eq!(
        queries::get_subject(db.conn(), game_id)
            .unwrap()
            .unwrap()
            .display_name,
        "Celeste Classic"
    );
    // Only applications can be marked.
    assert!(matches!(
        games::mark_as_game(db.conn_mut(), game_id, None, NOW),
        Err(twologit_storage::Error::Invalid(_))
    ));
    // Unmark by game id; the executable is remembered as "not a game".
    let changes = games::unmark_game(db.conn_mut(), game_id, NOW).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].link, None);
    let state = games::games_state(db.conn()).unwrap();
    assert!(state.links.is_empty());
    assert_eq!(state.asked, ["celeste.exe"]);
    assert_eq!(
        game_queries::list_games(db.conn(), &GameQuery::default(), NOW)
            .unwrap()
            .total,
        0
    );
    let (_, back) = games::mark_as_game(db.conn_mut(), app_id, None, NOW).unwrap();
    assert_eq!(back, game_id, "the same game comes back");
    assert_eq!(
        game_queries::list_games(db.conn(), &GameQuery::default(), NOW)
            .unwrap()
            .total,
        1
    );
    games::unmark_game(db.conn_mut(), app_id, NOW).unwrap();
    // A pending candidate unmarked through its application is rejected.
    let id = candidate_with_sessions(&mut db, "maybe.exe");
    let app = SubjectRef::application("maybe.exe", "Maybe").unwrap();
    db.observed(&app, ActivityKind::AppRunning, D0, Some(D0 + H), 60);
    let maybe = db.subject_id("application", "maybe.exe");
    games::unmark_game(db.conn_mut(), maybe, NOW).unwrap();
    let c = game_queries::get_candidate(db.conn(), id, NOW)
        .unwrap()
        .unwrap();
    assert_eq!(c.status, CandidateStatus::Rejected);
    assert_eq!(
        db.count("SELECT count(*) FROM span_corrections WHERE excluded = 1"),
        1
    );
}

#[test]
fn daily_rows_merge_sessions_per_local_day_and_split_at_midnight() {
    let mut db = Db::new();
    let hades = gl_game("steam:1145360", "Hades");
    // Local time = UTC+1. Day 1: 03:00-04:30 and 16:00-17:40 local.
    db.observed(
        &hades,
        ActivityKind::GameSession,
        D0 + 2 * H,
        Some(D0 + 3 * H + 30 * M),
        60,
    );
    db.observed(
        &hades,
        ActivityKind::GameSession,
        D0 + 15 * H,
        Some(D0 + 16 * H + 40 * M),
        60,
    );
    // 23:00 local day 1 -> 01:00 local day 2.
    db.observed(
        &hades,
        ActivityKind::GameSession,
        D0 + 22 * H,
        Some(D0 + 24 * H),
        60,
    );
    let daily = game_queries::games_daily(
        db.conn(),
        &GamesDailyQuery {
            from_ms: D0 - DAY,
            to_ms: D0 + 3 * DAY,
            subject_id: None,
        },
        NOW,
    )
    .unwrap();
    let rows: Vec<(&str, i64, u64)> = daily
        .rows
        .iter()
        .map(|r| (r.local_date.as_str(), r.total_ms, r.session_count))
        .collect();
    assert_eq!(
        rows,
        [
            ("2026-11-28", H, 1),
            ("2026-11-27", 90 * M + 100 * M + H, 3),
        ]
    );
    assert_eq!(daily.rows[0].name, "Hades");
    assert!(!daily.truncated);
    // Ranges too long are refused.
    assert!(
        game_queries::games_daily(
            db.conn(),
            &GamesDailyQuery {
                from_ms: 0,
                to_ms: 500 * DAY,
                subject_id: None
            },
            NOW
        )
        .is_err()
    );
}

#[test]
fn the_same_play_from_two_sources_counts_once() {
    let mut db = Db::new();
    let portal = gl_game("steam:620", "Portal 2");
    // The engine saw 10:00-12:00, GameLobbies 10:05-12:10 (UTC, offset 0).
    db.observed(
        &portal,
        ActivityKind::GameSession,
        D0 + 10 * H,
        Some(D0 + 12 * H),
        0,
    );
    db.imported(&portal, D0 + 10 * H + 5 * M, D0 + 12 * H + 10 * M, 0);
    // A separate evening session from GameLobbies only.
    db.imported(&portal, D0 + 20 * H, D0 + 21 * H, 0);
    let daily = game_queries::games_daily(
        db.conn(),
        &GamesDailyQuery {
            from_ms: D0,
            to_ms: D0 + DAY,
            subject_id: Some(db.subject_id("game", "steam:620")),
        },
        NOW,
    )
    .unwrap();
    assert_eq!(daily.rows.len(), 1);
    let r = &daily.rows[0];
    assert_eq!((r.total_ms, r.session_count), (2 * H + 10 * M + H, 2));
    assert_eq!(r.sources, ["gamelobby", "windows.apps"]);
    let g = &game_queries::list_games(db.conn(), &GameQuery::default(), NOW)
        .unwrap()
        .items[0];
    assert_eq!((g.total_ms, g.session_count), (3 * H + 10 * M, 2));
    assert_eq!(g.first_played_utc_ms, Some(D0 + 10 * H));
    assert_eq!(g.last_played_utc_ms, Some(D0 + 21 * H));
    assert!(!g.playing_now);
}

#[test]
fn active_play_is_the_foreground_time_of_the_game_executables() {
    let mut db = Db::new();
    let app = SubjectRef::application("hades.exe", "Hades").unwrap();
    db.observed(&app, ActivityKind::AppRunning, D0, Some(D0 + 3 * H), 0);
    let app_id = db.subject_id("application", "hades.exe");
    let (_, game_id) = games::mark_as_game(db.conn_mut(), app_id, None, NOW).unwrap();
    let game = gl_game("exe:hades.exe", "Hades");
    db.observed(&game, ActivityKind::GameSession, D0, Some(D0 + 3 * H), 0);
    // In front for 2 of the 3 hours (alt-tabbed out in between).
    db.observed(&app, ActivityKind::AppForeground, D0, Some(D0 + H), 0);
    db.observed(
        &app,
        ActivityKind::AppForeground,
        D0 + 2 * H,
        Some(D0 + 3 * H),
        0,
    );
    let g = &game_queries::list_games(db.conn(), &GameQuery::default(), NOW)
        .unwrap()
        .items[0];
    assert_eq!(
        (g.subject_id, g.total_ms, g.active_ms),
        (game_id, 3 * H, 2 * H)
    );
    // An open session counts up to now and is "playing".
    db.observed(&game, ActivityKind::GameSession, NOW - H, None, 0);
    let g = &game_queries::list_games(db.conn(), &GameQuery::default(), NOW)
        .unwrap()
        .items[0];
    assert!(g.playing_now);
    assert_eq!(g.total_ms, 4 * H);
    assert_eq!(g.last_played_utc_ms, Some(NOW));
    // Search.
    let q = GameQuery {
        search: Some("ade".into()),
        ..GameQuery::default()
    };
    assert_eq!(
        game_queries::list_games(db.conn(), &q, NOW).unwrap().total,
        1
    );
    let q = GameQuery {
        search: Some("zzz".into()),
        ..GameQuery::default()
    };
    assert_eq!(
        game_queries::list_games(db.conn(), &q, NOW).unwrap().total,
        0
    );
}

#[test]
fn reconcile_all_catches_up_after_a_crash() {
    let mut db = Db::new();
    let id = candidate_with_sessions(&mut db, "crash.exe");
    let provisional = game_ref("exe:crash.exe", "Suggested").subject_ref();
    let open = db.observed(
        &provisional,
        ActivityKind::GameSession,
        D0 + 20 * H,
        None,
        60,
    );
    games::answer_candidate(db.conn_mut(), id, &CandidateAnswer::NotGame, NOW).unwrap();
    // The engine died before the tracker ended the open span.
    spans::recover_open_spans(db.conn(), NOW).unwrap();
    let _ = open;
    assert_eq!(games::reconcile_all(db.conn_mut(), NOW).unwrap(), 1);
    assert_eq!(
        db.count("SELECT count(*) FROM span_corrections WHERE excluded = 1"),
        2
    );
}

#[test]
fn sync_state_round_trip() {
    let db = Db::new();
    assert!(
        games::load_sync_state(db.conn(), "gamelobby")
            .unwrap()
            .is_none()
    );
    let mut s = games::SyncState::new("gamelobby");
    s.status = "guard".into();
    s.guard_warning = Some("held".into());
    s.fingerprint = Some("1:2:3".into());
    s.counters_json = Some("{\"a\":1}".into());
    games::save_sync_state(db.conn(), &s, NOW).unwrap();
    assert_eq!(
        games::load_sync_state(db.conn(), "gamelobby").unwrap(),
        Some(s.clone())
    );
    // The table enforces guard <=> warning.
    s.guard_warning = None;
    assert!(games::save_sync_state(db.conn(), &s, NOW).is_err());
}

#[test]
fn an_engine_game_without_link_or_candidate_never_counts() {
    // E.g. storing its candidate row failed but the provisional span was
    // stored: the new `exe:` subject is created excluded.
    let mut db = Db::new();
    let orphan = gl_game("exe:orphan.exe", "Orphan");
    db.observed(&orphan, ActivityKind::GameSession, D0, Some(D0 + H), 0);
    let id = db.subject_id("game", "exe:orphan.exe");
    assert!(
        queries::get_subject(db.conn(), id)
            .unwrap()
            .unwrap()
            .excluded
    );
    assert_eq!(
        game_queries::list_games(db.conn(), &GameQuery::default(), NOW)
            .unwrap()
            .total,
        0
    );
    let totals = queries::totals(
        db.conn(),
        &twologit_core::query::TotalsQuery {
            from_ms: D0,
            to_ms: NOW,
            group_by: twologit_core::query::TotalsGroupBy::Kind,
            limit: 10,
        },
        NOW,
    )
    .unwrap();
    assert!(totals.rows.is_empty(), "{totals:?}");
    // Even included by hand, an unlinked engine game does not count as a game.
    twologit_storage::edits::set_subject_excluded(db.conn(), id, false, NOW).unwrap();
    assert_eq!(
        game_queries::list_games(db.conn(), &GameQuery::default(), NOW)
            .unwrap()
            .total,
        0
    );
    // Store games are created included as before.
    db.imported(&gl_game("steam:1", "One"), D0, D0 + H, 0);
    assert!(
        !queries::get_subject(db.conn(), db.subject_id("game", "steam:1"))
            .unwrap()
            .unwrap()
            .excluded
    );
}

#[test]
fn same_as_an_excluded_game_is_refused() {
    let mut db = Db::new();
    db.imported(&gl_game("steam:7", "Seven"), D0, D0 + H, 0);
    let target = db.subject_id("game", "steam:7");
    twologit_storage::edits::set_subject_excluded(db.conn(), target, true, NOW).unwrap();
    let id = candidate_with_sessions(&mut db, "seven.exe");
    assert!(matches!(
        games::answer_candidate(
            db.conn_mut(),
            id,
            &CandidateAnswer::SameAs {
                game_subject_id: target
            },
            NOW
        ),
        Err(twologit_storage::Error::Invalid(_))
    ));
}

#[test]
fn unmarking_a_same_as_executable_stops_reattribution() {
    let mut db = Db::new();
    db.imported(&gl_game("steam:620", "Portal 2"), D0, D0 + H, 0);
    let target = db.subject_id("game", "steam:620");
    let id = candidate_with_sessions(&mut db, "portal2.exe");
    let provisional = game_ref("exe:portal2.exe", "Suggested").subject_ref();
    let open = db.observed(
        &provisional,
        ActivityKind::GameSession,
        D0 + 30 * H,
        None,
        0,
    );
    games::answer_candidate(
        db.conn_mut(),
        id,
        &CandidateAnswer::SameAs {
            game_subject_id: target,
        },
        NOW,
    )
    .unwrap();
    let app = SubjectRef::application("portal2.exe", "Portal 2").unwrap();
    db.observed(&app, ActivityKind::AppRunning, D0, Some(D0 + H), 0);
    let app_id = db.subject_id("application", "portal2.exe");
    games::unmark_game(db.conn_mut(), app_id, NOW).unwrap();
    let c = game_queries::get_candidate(db.conn(), id, NOW)
        .unwrap()
        .unwrap();
    assert_ne!(c.game_subject_id, Some(target));
    // The span still open at the unmark is not re-attributed afterwards.
    spans::close_span(db.conn(), open, D0 + 31 * H, 0, EndReason::UserEdit, NOW).unwrap();
    games::reconcile_all(db.conn_mut(), NOW).unwrap();
    let reattributed = db.count(&format!(
        "SELECT count(*) FROM span_corrections WHERE corrected_subject_id = {target}"
    ));
    assert_eq!(
        reattributed, 1,
        "only the one re-attributed before the unmark"
    );
}

#[test]
fn a_populated_v2_database_upgrades_to_v3() {
    use twologit_storage::migrations::{self, MIGRATIONS};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("2logit.db");
    {
        let mut conn = Connection::open(&path).unwrap();
        migrations::migrate_with(&mut conn, &MIGRATIONS[..2]).unwrap();
        conn.execute_batch(
            "INSERT INTO app_meta (key, value) VALUES ('device_id', '11111111-1111-4111-8111-111111111111'), ('created_at', '1');
             INSERT INTO devices (id, name, kind, is_local, first_seen_utc_ms)
                 VALUES ('11111111-1111-4111-8111-111111111111', 'This PC', 'pc', 1, 0);
             INSERT INTO sources (id, kind, display_name) VALUES ('windows.apps', 'local_observer', 'Windows applications');
             INSERT INTO subjects (uuid, kind, canonical_key, detected_name, created_utc_ms, updated_utc_ms)
                 VALUES ('00000000-0000-4000-8000-000000000001', 'application', 'hades.exe', 'Hades', 0, 0);
             INSERT INTO activity_spans (uuid, subject_id, kind, device_id, source_id, start_utc_ms,
                 end_utc_ms, last_seen_utc_ms, start_tz_offset_min, end_tz_offset_min, tracking_method,
                 confidence, status, end_reason, created_utc_ms, updated_utc_ms)
                 VALUES ('00000000-0000-4000-8000-000000000002', 1, 'app_running',
                         '11111111-1111-4111-8111-111111111111', 'windows.apps', 1000, 5000, 5000, 60, 60,
                         'observed', 'exact', 'closed', 'exited', 0, 0);
             INSERT INTO span_corrections (span_id, excluded, note, updated_utc_ms) VALUES (1, 1, 'mine', 0);",
        )
        .unwrap();
    }
    let mut db = Database::open(&path).unwrap();
    assert_eq!(
        db.schema_version(),
        twologit_storage::migrations::latest_version()
    );
    let count = |db: &Database, sql: &str| -> i64 {
        db.connection().query_row(sql, [], |r| r.get(0)).unwrap()
    };
    assert_eq!(count(&db, "SELECT count(*) FROM activity_spans"), 1);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM span_corrections WHERE note = 'mine'"
        ),
        1
    );
    assert_eq!(count(&db, "SELECT count(*) FROM game_candidates"), 0);
    assert_eq!(db.device_id(), "11111111-1111-4111-8111-111111111111");
    // The new tables work on the upgraded file.
    let app_id = count(
        &db,
        "SELECT id FROM subjects WHERE canonical_key = 'hades.exe'",
    );
    let (_, game_id) = games::mark_as_game(db.connection_mut(), app_id, None, NOW).unwrap();
    assert!(game_id > app_id);
}
