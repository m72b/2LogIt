//! Tiny command-line client for the running engine.
//!
//!     cargo run -p twologit-ipc --example engine_ctl -- <command> [args]
//!
//! Commands:
//!   status | ping | shutdown
//!   db-info                 schema version, file sizes, row counts
//!   devices | sources | categories
//!   subjects [limit] [search]
//!   spans [limit] [offset]  newest first, original and effective values
//!   span <id>               one span with corrections, history and tags
//!   totals [hours] [kind|subject]   totals over the last N hours (default 24)
//!   exclude <subject id> | include <subject id>   stop / resume tracking a subject
//!   settings                get the engine settings
//!   set-idle <seconds>      change the idle threshold (60..=3600)
//!   candidates              pending game candidates
//!   answer <id> game <name> | answer <id> not-game | answer <id> same-as <game id>
//!   mark-game <app subject id> [name] | unmark-game <subject id>
//!   games [limit] [search]  per-game summary
//!   games-daily [days] [game subject id]   one row per game per local day
//!   games-settings | set-game-source engine|gamelobby
//!   gl-status | gl-sync | gl-accept        GameLobbies import
//!   media-status | media-settings          media tracking
//!   set-media controls|players|mpc-web on|off | set-media-port <port>
//!   media-daily [days] [show|movie|video|music ...]   one row per group per day
//!   media-sessions <subject id> [days]     playback spans of a show/movie/...
//!   import <path> [auto|spotify|youtube]   import a history file (Feature 8a)
//!   imports | import-status <id> | cancel-import <id> | remove-import <id>
//!   import-accept <id> | views-daily [days]
//!
//! Data commands print the engine's JSON response.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use twologit_core::GameSource;
use twologit_ipc::model::{
    CandidateAnswer, GameQuery, GamesDailyQuery, ImportHint, MediaDailyQuery, MediaSessionsQuery,
    MediaType, MediaViewsDailyQuery, SecretString, SpanQuery, SubjectQuery, TotalsGroupBy,
    TotalsQuery,
};
use twologit_ipc::{Client, IpcError};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().cloned().unwrap_or_else(|| "status".into());
    if let Err(e) = run(&command, &args[args.len().min(1)..]).await {
        eprintln!("error: {e}");
        std::process::exit(match e {
            IpcError::EngineNotRunning => 2,
            _ => 1,
        });
    }
}

fn arg<T: std::str::FromStr>(args: &[String], i: usize, default: T) -> T {
    match args.get(i) {
        Some(s) => s
            .parse()
            .unwrap_or_else(|_| usage(&format!("bad argument '{s}'"))),
        None => default,
    }
}

fn usage(problem: &str) -> ! {
    eprintln!(
        "{problem}\nusage: engine_ctl status|ping|shutdown|db-info|devices|sources|categories|\
         subjects [limit] [search]|spans [limit] [offset]|span <id>|totals [hours] [kind|subject]|\
         exclude <id>|include <id>|settings|set-idle <seconds>|candidates|\
         answer <id> game <name>|not-game|same-as <game id>|mark-game <id> [name]|\
         unmark-game <id>|games [limit] [search]|games-daily [days] [game id]|games-settings|\
         set-game-source engine|gamelobby|gl-status|gl-sync|gl-accept|media-status|\
         media-settings|set-media controls|players|mpc-web on|off|set-media-port <port>|\
         media-daily [days] [types]|media-sessions <id> [days]|import <path> [kind]|imports|\
         import-status <id>|cancel-import <id>|remove-import <id>|import-accept <id>|views-daily [days]|\
         song-covers <search>"
    );
    std::process::exit(64);
}

fn print_json<T: Serialize>(value: &T) {
    match serde_json::to_string_pretty(value) {
        Ok(json) => println!("{json}"),
        Err(e) => eprintln!("could not format the response: {e}"),
    }
}

async fn run(command: &str, args: &[String]) -> Result<(), IpcError> {
    let mut client = Client::connect_current_user().await?;
    match command {
        "ping" => {
            client.ping().await?;
            println!("pong (engine {})", client.engine_version());
        }
        "status" => println!("{:#?}", client.status().await?),
        "shutdown" => {
            client.shutdown().await?;
            println!("engine acknowledged shutdown");
        }
        "import" => {
            let path = args.first().unwrap_or_else(|| usage("import needs a path"));
            let kind = match args.get(1).map(String::as_str) {
                None | Some("auto") => ImportHint::Auto,
                Some("spotify") => ImportHint::Spotify,
                Some("youtube") => ImportHint::Youtube,
                Some(other) => usage(&format!("unknown kind '{other}'")),
            };
            print_json(
                &client
                    .import_file(SecretString::new(path.clone()), kind)
                    .await?,
            );
        }
        "imports" => print_json(&client.list_imports().await?),
        "import-status" | "cancel-import" | "remove-import" | "import-accept" => {
            let id: i64 = args
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| usage("needs an import id"));
            match command {
                "import-status" => print_json(&client.import_status(id).await?),
                "cancel-import" => print_json(&client.cancel_import(id).await?),
                "remove-import" => print_json(&client.remove_import(id).await?),
                _ => print_json(&client.import_accept_changes(id).await?),
            }
        }
        "views-daily" => {
            let days: i64 = arg(args, 0, 30);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            let q = MediaViewsDailyQuery {
                from_ms: now - days * 86_400_000,
                to_ms: now,
                subject_id: None,
                media_types: vec![],
            };
            print_json(&client.media_views_daily(&q).await?);
        }
        "db-info" => print_json(&client.db_info().await?),
        "devices" => print_json(&client.devices().await?),
        "sources" => print_json(&client.sources().await?),
        "categories" => print_json(&client.categories().await?),
        "subjects" => {
            let query = SubjectQuery {
                limit: arg(args, 0, 50),
                search: args.get(1).cloned(),
                include_excluded: true,
                ..SubjectQuery::default()
            };
            print_json(&client.subjects(&query).await?);
        }
        "song-covers" => {
            // Song covers of the music tracks matching a search (protocol
            // 10): [{key, subject_id, cover}] (cover with its data URI).
            let search = args
                .first()
                .cloned()
                .unwrap_or_else(|| usage("song-covers needs a search"));
            let query = SubjectQuery {
                kind: Some(twologit_ipc::model::SubjectKind::MusicTrack),
                search: Some(search),
                limit: 50,
                ..SubjectQuery::default()
            };
            let subjects = client.subjects(&query).await?.items;
            let mut out = Vec::new();
            for chunk in subjects.chunks(1) {
                let answer = client.song_covers(vec![chunk[0].id]).await?;
                let cover = answer.items.into_iter().next().and_then(|e| e.cover);
                out.push(serde_json::json!({
                    "key": chunk[0].canonical_key,
                    "subject_id": chunk[0].id,
                    "cover": cover,
                }));
            }
            print_json(&out);
        }
        "spans" => {
            let query = SpanQuery {
                limit: arg(args, 0, 20),
                offset: arg(args, 1, 0),
                ..SpanQuery::default()
            };
            print_json(&client.spans(&query).await?);
        }
        "span" => {
            let id: i64 = args
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| usage("span needs a numeric id"));
            print_json(&client.span(id).await?);
        }
        "totals" => {
            let hours: i64 = arg(args, 0, 24);
            let group_by = match args.get(1).map(String::as_str) {
                None | Some("kind") => TotalsGroupBy::Kind,
                Some("subject") => TotalsGroupBy::Subject,
                Some(other) => usage(&format!("unknown grouping '{other}'")),
            };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            let query = TotalsQuery {
                from_ms: now.saturating_sub(hours.saturating_mul(3_600_000)),
                to_ms: now,
                group_by,
                limit: 100,
            };
            print_json(&client.totals(&query).await?);
        }
        "exclude" | "include" => {
            let id: i64 = args
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| usage("exclude/include needs a numeric subject id"));
            print_json(
                &client
                    .set_subject_excluded(id, command == "exclude")
                    .await?,
            );
        }
        "settings" => print_json(&client.settings().await?),
        "set-idle" => {
            let secs: u32 = args
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| usage("set-idle needs a number of seconds"));
            print_json(&client.set_settings(secs).await?);
        }
        "candidates" => print_json(&client.game_candidates().await?),
        "answer" => {
            let id: i64 = args
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| usage("answer needs a candidate id"));
            let answer = match args.get(1).map(String::as_str) {
                Some("game") if args.len() > 2 => CandidateAnswer::Game {
                    name: args[2..].join(" "),
                },
                Some("not-game") => CandidateAnswer::NotGame,
                Some("same-as") => CandidateAnswer::SameAs {
                    game_subject_id: args
                        .get(2)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or_else(|| usage("same-as needs a game subject id")),
                },
                _ => usage("answer <id> game <name> | not-game | same-as <game id>"),
            };
            print_json(&client.answer_game_candidate(id, answer).await?);
        }
        "mark-game" | "unmark-game" => {
            let id: i64 = args
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| usage("needs a subject id"));
            if command == "mark-game" {
                let name = (args.len() > 1).then(|| args[1..].join(" "));
                print_json(&client.mark_as_game(id, name).await?);
            } else {
                print_json(&client.unmark_game(id).await?);
            }
        }
        "games" => {
            let query = GameQuery {
                limit: arg(args, 0, 50),
                search: args.get(1).cloned(),
                ..GameQuery::default()
            };
            print_json(&client.games(&query).await?);
        }
        "games-daily" => {
            let days: i64 = arg(args, 0, 30);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            let query = GamesDailyQuery {
                from_ms: now.saturating_sub(days.saturating_mul(86_400_000)),
                to_ms: now,
                subject_id: args.get(1).and_then(|s| s.parse().ok()),
            };
            print_json(&client.games_daily(&query).await?);
        }
        "games-settings" => print_json(&client.games_settings().await?),
        "set-game-source" => {
            let source = match args.first().map(String::as_str) {
                Some("engine") => GameSource::Engine,
                Some("gamelobby") => GameSource::Gamelobby,
                _ => usage("set-game-source engine|gamelobby"),
            };
            print_json(&client.set_games_settings(source).await?);
        }
        "gl-status" => print_json(&client.gamelobby_status().await?),
        "gl-sync" => print_json(&client.gamelobby_sync_now().await?),
        "gl-accept" => print_json(&client.gamelobby_accept_changes().await?),
        "media-status" => print_json(&client.media_status().await?),
        "media-settings" => print_json(&client.media_settings().await?),
        "set-media" => {
            let mut s = client.media_settings().await?;
            let on = match args.get(1).map(String::as_str) {
                Some("on") => true,
                Some("off") => false,
                _ => usage("set-media controls|players|mpc-web on|off | set-media port <n>"),
            };
            match args.first().map(String::as_str) {
                Some("controls") => s.media_controls = on,
                Some("players") => s.local_players = on,
                Some("mpc-web") => s.mpc_web = on,
                _ => usage("set-media controls|players|mpc-web on|off"),
            }
            print_json(&client.set_media_settings(s).await?);
        }
        "set-media-port" => {
            let mut s = client.media_settings().await?;
            s.mpc_web_port = arg(args, 0, s.mpc_web_port);
            print_json(&client.set_media_settings(s).await?);
        }
        "media-daily" => {
            let days: i64 = arg(args, 0, 7);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            let media_types = args[args.len().min(1)..]
                .iter()
                .map(|t| match t.as_str() {
                    "show" => MediaType::Show,
                    "movie" => MediaType::Movie,
                    "video" => MediaType::Video,
                    "music" => MediaType::Music,
                    other => usage(&format!("unknown media type '{other}'")),
                })
                .collect();
            let query = MediaDailyQuery {
                service: None,
                from_ms: now.saturating_sub(days.saturating_mul(86_400_000)),
                to_ms: now,
                subject_id: None,
                media_types,
            };
            print_json(&client.media_daily(&query).await?);
        }
        "media-sessions" => {
            let id: i64 = args
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| usage("media-sessions needs a subject id"));
            let days: i64 = arg(args, 1, 7);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            let query = MediaSessionsQuery {
                service: None,
                subject_id: id,
                from_ms: now.saturating_sub(days.saturating_mul(86_400_000)),
                to_ms: now,
                limit: 100,
                offset: 0,
            };
            print_json(&client.media_sessions(&query).await?);
        }
        other => usage(&format!("unknown command '{other}'")),
    }
    Ok(())
}
