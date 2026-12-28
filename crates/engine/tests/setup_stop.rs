//! The installer's "stop the installed engine" against a real second process
//! on a pipe of its own; the user's own engine is never contacted.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use twologit_engine::setup::{Outcome, stop};
use twologit_ipc::{EngineApi, EngineStatus, IpcServer};

const PIPE_ENV: &str = "TWOLOGIT_TEST_SETUP_PIPE";
const READY_ENV: &str = "TWOLOGIT_TEST_SETUP_READY";
/// What the child does after the request: "end" or "stay".
const THEN_ENV: &str = "TWOLOGIT_TEST_SETUP_THEN";

struct FakeEngine;

impl EngineApi for FakeEngine {
    fn status(&self) -> EngineStatus {
        EngineStatus {
            engine_version: "t".into(),
            uptime_secs: 0,
            pid: std::process::id(),
            db_schema_version: 1,
            provider_count: 0,
            paused_until_ms: None,
        }
    }
    fn version(&self) -> String {
        "t".into()
    }
}

/// Not a test: the body of the child processes below.
#[tokio::test]
async fn child_engine() {
    let Ok(pipe) = std::env::var(PIPE_ENV) else {
        return;
    };
    let server = IpcServer::start(&pipe, Arc::new(FakeEngine)).unwrap();
    std::fs::write(std::env::var(READY_ENV).unwrap(), "").unwrap();
    // The limit keeps a failed test from leaving a process behind.
    let _ = tokio::time::timeout(Duration::from_secs(20), server.shutdown_requested()).await;
    if std::env::var(THEN_ENV).as_deref() == Ok("stay") {
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
    server.stop().await;
}

struct Installed {
    exe: PathBuf,
    pipe: String,
    child: Child,
    // Last, so that the child has ended before its folder is removed.
    _dir: tempfile::TempDir,
}

impl Drop for Installed {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A copy of this test program, running as "the engine" from its own folder.
fn installed(tag: &str, then: &str) -> Installed {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("2logit-engine.exe");
    let ready = dir.path().join("ready");
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let pipe = format!(r"\\.\pipe\2LogIt.test.setup.{tag}.{}", std::process::id());
    let child = Command::new(&exe)
        .args(["--exact", "child_engine"])
        .env(PIPE_ENV, &pipe)
        .env(READY_ENV, &ready)
        .env(THEN_ENV, then)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let engine = Installed {
        exe,
        pipe,
        child,
        _dir: dir,
    };
    let start = Instant::now();
    while !ready.exists() {
        assert!(start.elapsed() < Duration::from_secs(15), "child not ready");
        std::thread::sleep(Duration::from_millis(50));
    }
    engine
}

fn stop_one(exe: &Path, pipe: &str, secs: u64) -> Outcome {
    stop(&[exe.to_owned()], pipe, Duration::from_secs(secs))
}

#[test]
fn stops_the_installed_engine_and_frees_its_file() {
    let mut engine = installed("ends", "end");
    let both = [
        engine.exe.with_file_name("elsewhere.exe"),
        engine.exe.clone(),
    ];
    assert_eq!(
        stop(&both, &engine.pipe, Duration::from_secs(15)),
        Outcome::Stopped
    );
    assert!(engine.child.wait().unwrap().success(), "ended by itself");
    std::fs::remove_file(&engine.exe).expect("the file is free");
}

#[test]
fn reports_an_engine_that_does_not_end_and_leaves_it_running() {
    let mut engine = installed("stays", "stay");
    assert_eq!(stop_one(&engine.exe, &engine.pipe, 1), Outcome::StillInUse);
    assert!(engine.child.try_wait().unwrap().is_none(), "not killed");
}

/// The file is in use, but the engine on the pipe runs from another place.
#[test]
fn never_stops_an_engine_from_another_place() {
    let mut other = installed("other", "end");
    let own = std::env::current_exe().unwrap();
    assert_eq!(stop_one(&own, &other.pipe, 1), Outcome::StillInUse);
    assert!(other.child.try_wait().unwrap().is_none(), "still running");
}

#[test]
fn nothing_to_stop() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("2logit-engine.exe");
    let pipe = r"\\.\pipe\2LogIt.test.setup.none";
    assert_eq!(stop_one(&exe, pipe, 5), Outcome::NotRunning);
    std::fs::write(&exe, "x").unwrap();
    assert_eq!(stop_one(&exe, pipe, 5), Outcome::NotRunning);
    assert_eq!(std::fs::read(&exe).unwrap(), b"x", "only looked at");
}
