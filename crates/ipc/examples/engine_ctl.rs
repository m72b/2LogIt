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
//!
//! Data commands print the engine's JSON response.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use twologit_ipc::model::{SpanQuery, SubjectQuery, TotalsGroupBy, TotalsQuery};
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
         exclude <id>|include <id>|settings|set-idle <seconds>"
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
                from_ms: now - hours * 3_600_000,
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
        other => usage(&format!("unknown command '{other}'")),
    }
    Ok(())
}
