//! Starts a real engine (real SQLite file in a temp dir, real named pipe) and
//! talks to it with the real client.

use std::time::Duration;

use twologit_core::AppPaths;
use twologit_engine::{Engine, EngineError, EngineOptions};
use twologit_ipc::{Client, IpcError};

#[tokio::test]
async fn engine_serves_status_and_shuts_down_on_request() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.engine.{}", std::process::id());

    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe_name.clone(),
    })
    .expect("engine starts");

    let mut client = Client::connect(&pipe_name).await.unwrap();
    client.ping().await.unwrap();
    let status = client.status().await.unwrap();
    assert_eq!(status.engine_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(status.pid, std::process::id());
    assert_eq!(status.db_schema_version, 1);
    assert_eq!(status.provider_count, 0);

    assert!(paths.database_path().is_file(), "database was created");

    client.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), engine.shutdown_requested())
        .await
        .expect("engine sees the shutdown request");
    drop(client);
    engine.shutdown().await;

    assert!(Client::connect(&pipe_name).await.is_err());
}

#[tokio::test]
async fn second_engine_on_same_pipe_fails_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.engine2.{}", std::process::id());
    let start = |sub: &str| {
        Engine::start(EngineOptions {
            paths: AppPaths::under_root(tmp.path().join(sub)),
            pipe_name: pipe_name.clone(),
        })
    };
    let first = start("a").expect("first engine starts");
    assert!(
        matches!(start("b"), Err(EngineError::Ipc(IpcError::PipeInUse))),
        "pipe name is already owned"
    );
    // The pipe is claimed before the database is opened, so the second
    // engine left no trace.
    assert!(
        !AppPaths::under_root(tmp.path().join("b"))
            .database_path()
            .exists(),
        "second engine must not open a database"
    );
    first.shutdown().await;
}
