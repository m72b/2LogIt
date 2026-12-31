//! Runs a real engine with every tracker on a temporary profile and its own
//! pipe, so its CPU time and memory can be read from outside. Ignored by
//! default: `cargo test --release -p twologit-engine --test idle -- --ignored`

use std::time::Duration;

use twologit_core::AppPaths;
use twologit_engine::{Engine, EngineOptions, EngineSettings, GameLobbyDb};

#[tokio::test]
#[ignore = "measurement, not a check"]
async fn engine_with_all_trackers() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Engine::start(EngineOptions {
        paths: AppPaths::under_root(tmp.path()),
        pipe_name: format!(r"\\.\pipe\2LogIt.test.idle.{}", std::process::id()),
        settings: EngineSettings {
            // Never read the real GameLobbies file or show a notification.
            gamelobby_db: GameLobbyDb::Disabled,
            notifications: false,
            ..EngineSettings::default()
        },
    })
    .expect("engine starts");
    tokio::time::sleep(Duration::from_secs(80)).await;
    engine.shutdown().await;
}
