//! Game tracking through a real engine and the real client: game source
//! switched live, the GameLobbies import (against a temporary GameLobbies
//! database), candidates answered over IPC, the games list and daily rows.

use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;
use twologit_core::query::{
    CandidateAnswer, CandidateStatus, GameQuery, GameSignal, GamesDailyQuery,
};
use twologit_core::{
    ActivityKind, AppPaths, GameSource, ProviderEvent, SourceId, SourceKind, SpanKey, SpanStart,
    SubjectRef,
};
use twologit_engine::{Engine, EngineOptions, EngineSettings, GameLobbyDb};
use twologit_ipc::model::SubjectQuery;
use twologit_ipc::{Client, ErrorCode, IpcError};
use twologit_storage::games::{self, GameRef, NewCandidate};

const H: i64 = 3_600_000;

fn fake_gamelobby(dir: &Path, now: i64) -> std::path::PathBuf {
    let path = dir.join("library.sqlite");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE games(id TEXT PRIMARY KEY,title TEXT NOT NULL COLLATE NOCASE,cover TEXT,defaultCover TEXT,store TEXT NOT NULL,genre TEXT,playtimeMinutes INTEGER NOT NULL DEFAULT 0,playtimeSeconds INTEGER NOT NULL DEFAULT 0,lastPlayed INTEGER,hidden INTEGER NOT NULL DEFAULT 0,favorite INTEGER NOT NULL DEFAULT 0,routes TEXT NOT NULL DEFAULT '[]');
         CREATE TABLE play_sessions(id INTEGER PRIMARY KEY,gameId TEXT NOT NULL,startedAt INTEGER NOT NULL,endedAt INTEGER,seconds INTEGER NOT NULL DEFAULT 0,source TEXT NOT NULL, edited INTEGER NOT NULL DEFAULT 0, interrupted INTEGER NOT NULL DEFAULT 0);
         PRAGMA user_version = 1;
         INSERT INTO games(id,title,store) VALUES ('steam:620','Portal 2','steam'), ('gog:1','Gog Game','gog');",
    )
    .unwrap();
    for (id, game, start, end) in [
        (1, "steam:620", now - 30 * H, now - 29 * H),
        (2, "steam:620", now - 26 * H, now - 25 * H),
        (3, "gog:1", now - 5 * H, now - 4 * H),
    ] {
        conn.execute(
            "INSERT INTO play_sessions(id,gameId,startedAt,endedAt,source) VALUES (?1,?2,?3,?4,'t')",
            rusqlite::params![id, game, start, end],
        )
        .unwrap();
    }
    path
}

async fn wait_imported(client: &mut Client, n: u64) {
    for _ in 0..100 {
        let s = client.gamelobby_status().await.unwrap();
        if s.counts.imported_sessions == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the import did not reach {n} sessions");
}

#[tokio::test]
async fn game_source_switch_import_and_answers_over_ipc() {
    let tmp = tempfile::tempdir().unwrap();
    let gl_dir = tempfile::tempdir().unwrap();
    let now = twologit_storage::clock::system_now_ms();
    let gl = fake_gamelobby(gl_dir.path(), now);
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.games.{}", std::process::id());
    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings {
            gamelobby_db: GameLobbyDb::Path(gl.clone()),
            ..EngineSettings::without_tracking()
        },
    })
    .expect("engine starts");
    let mut client = Client::connect(&pipe_name).await.unwrap();

    // Default: the engine is the game source, the import is off.
    assert_eq!(
        client.games_settings().await.unwrap().source,
        GameSource::Engine
    );
    let status = client.gamelobby_status().await.unwrap();
    assert!(!status.mode_active);
    assert!(status.installed);
    assert_eq!(status.counts.imported_sessions, 0);

    // Switch live: written to config.toml, the import starts at once.
    let s = client
        .set_games_settings(GameSource::Gamelobby)
        .await
        .unwrap();
    assert_eq!(s.source, GameSource::Gamelobby);
    let text = std::fs::read_to_string(paths.config_path()).unwrap();
    assert!(text.contains("source = \"gamelobby\""), "{text}");
    wait_imported(&mut client, 3).await;
    let status = client.gamelobby_sync_now().await.unwrap();
    assert!(status.mode_active);
    assert_eq!(status.schema_ok, Some(true));
    assert_eq!(status.counts.games, 2);
    assert_eq!(status.counts.last_inserted, 0, "re-sync is idempotent");

    let games_page = client.games(&GameQuery::default()).await.unwrap();
    assert_eq!(games_page.total, 2);
    assert_eq!(games_page.items[0].name, "Gog Game", "most recent first");
    let portal = games_page
        .items
        .iter()
        .find(|g| g.canonical_key == "steam:620")
        .unwrap();
    assert_eq!((portal.total_ms, portal.session_count), (2 * H, 2));
    assert_eq!(portal.sources, ["gamelobby"]);
    let daily = client
        .games_daily(&GamesDailyQuery {
            from_ms: now - 3 * 24 * H,
            to_ms: now,
            subject_id: None,
        })
        .await
        .unwrap();
    let total: i64 = daily.rows.iter().map(|r| r.total_ms).sum();
    assert_eq!(total, 3 * H);
    assert!(daily.rows.iter().all(|r| r.local_date.len() == 10));

    // A candidate (as the tracker would create it), answered over IPC.
    let candidate = engine
        .writer()
        .exec_blocking(|conn| {
            games::create_candidate(
                conn,
                &NewCandidate {
                    exe_key: "portal2.exe".into(),
                    exe_name: "portal2.exe".into(),
                    suggested_name: Some("Portal 2".into()),
                    signal: GameSignal::Fullscreen,
                    game: GameRef {
                        canonical_key: "exe:portal2.exe".into(),
                        name: "Portal 2".into(),
                    },
                    first_seen_utc_ms: 1,
                },
            )
        })
        .unwrap()
        .unwrap();
    let pending = client.game_candidates().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].signal, GameSignal::Fullscreen);
    let answered = client
        .answer_game_candidate(
            candidate,
            CandidateAnswer::SameAs {
                game_subject_id: portal.subject_id,
            },
        )
        .await
        .unwrap();
    assert_eq!(answered.status, CandidateStatus::Confirmed);
    assert_eq!(answered.game_subject_id, Some(portal.subject_id));
    assert!(client.game_candidates().await.unwrap().is_empty());
    match client
        .answer_game_candidate(candidate, CandidateAnswer::NotGame)
        .await
    {
        Err(IpcError::Remote { code, .. }) => assert_eq!(code, ErrorCode::Conflict),
        other => panic!("{other:?}"),
    }
    let portal = client
        .games(&GameQuery::default())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|g| g.canonical_key == "steam:620")
        .unwrap();
    assert_eq!(portal.executables, ["portal2.exe"]);

    // Mark an application as a game and unmark it.
    let source = SourceId::new("test.observer").unwrap();
    let sink = engine.event_sink();
    sink.emit(ProviderEvent::RegisterSource {
        id: source.clone(),
        kind: SourceKind::LocalObserver,
        display_name: "Test".into(),
    });
    sink.emit(ProviderEvent::SpanStarted(SpanStart::observed(
        SpanKey::new(source, 1),
        SubjectRef::application("Celeste.exe", "Celeste").unwrap(),
        ActivityKind::AppRunning,
        now - H,
        0,
    )));
    engine.writer().flush_blocking().unwrap();
    let app = client
        .subjects(&SubjectQuery {
            search: Some("celeste".into()),
            ..SubjectQuery::default()
        })
        .await
        .unwrap()
        .items
        .remove(0);
    let game = client
        .mark_as_game(app.id, Some("Celeste".into()))
        .await
        .unwrap();
    assert_eq!(game.canonical_key, "exe:celeste.exe");
    assert_eq!(client.games(&GameQuery::default()).await.unwrap().total, 3);
    client.unmark_game(app.id).await.unwrap();
    assert_eq!(
        client.games(&GameQuery::default()).await.unwrap().total,
        2,
        "unmarked: hidden"
    );
    match client.mark_as_game(game.id, None).await {
        Err(IpcError::Remote { code, .. }) => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("{other:?}"),
    }

    // Back to the engine as the game source: the import stops, its data stays.
    client.set_games_settings(GameSource::Engine).await.unwrap();
    let status = client.gamelobby_status().await.unwrap();
    assert!(!status.mode_active);
    assert_eq!(client.games(&GameQuery::default()).await.unwrap().total, 2);

    client.shutdown().await.unwrap();
    engine.shutdown().await;
}
