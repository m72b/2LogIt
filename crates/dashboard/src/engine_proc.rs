//! Starting and stopping the engine from the dashboard.
//!
//! The engine is a separate, windowless process that outlives the dashboard.
//! Starting it spawns the exe detached (no console, no inherited handles);
//! stopping it goes through the IPC `Shutdown` request.

use std::future::Future;
use std::io;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use twologit_ipc::{Client, EngineStatus, IpcError};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessW, DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::core::{HSTRING, PWSTR};

/// How long to wait for a freshly started engine to answer.
pub const START_WAIT: Duration = Duration::from_secs(3);
/// How long to wait for a stopping engine to release its pipe.
pub const STOP_WAIT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// A failure with a stable code for the page and a message to show.
#[derive(Debug)]
pub struct ProcError {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct StartResult {
    /// True if an engine already answered, so nothing was launched.
    pub already_running: bool,
    pub status: EngineStatus,
}

/// Spawn `exe` detached: no window, not attached to our console, its own
/// working directory, and no inherited handles. Returns the new process id.
pub fn spawn_detached(exe: &Path) -> io::Result<u32> {
    let exe_str = exe
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path is not valid Unicode"))?;
    if exe_str.contains('"') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a quote",
        ));
    }
    // CreateProcessW may modify the command line buffer: give it a writable one.
    let mut cmd: Vec<u16> = format!("\"{exe_str}\"")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let dir = exe.parent().map(|p| HSTRING::from(p.as_os_str()));
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: `cmd` is a writable NUL-terminated buffer that outlives the call;
    // all other pointers are valid or null. bInheritHandles is false.
    unsafe {
        CreateProcessW(
            &HSTRING::from(exe_str),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | DETACHED_PROCESS,
            None,
            dir.as_ref().map_or(windows::core::PCWSTR::null(), |d| {
                windows::core::PCWSTR(d.as_ptr())
            }),
            &startup,
            &mut info,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
        let _ = CloseHandle(info.hThread);
        let _ = CloseHandle(info.hProcess);
    }
    Ok(info.dwProcessId)
}

/// Call `probe` every `interval` until it returns `Some` or `total` elapsed.
/// The probe always runs at least once.
pub async fn poll_until<T, Fut>(
    total: Duration,
    interval: Duration,
    mut probe: impl FnMut() -> Fut,
) -> Option<T>
where
    Fut: Future<Output = Option<T>>,
{
    let start = tokio::time::Instant::now();
    loop {
        if let Some(v) = probe().await {
            return Some(v);
        }
        if start.elapsed() >= total {
            return None;
        }
        tokio::time::sleep(interval).await;
    }
}

async fn current_status() -> Result<EngineStatus, IpcError> {
    Client::connect_current_user().await?.status().await
}

/// Start the engine at `exe` unless one already answers, then wait up to
/// `wait` for it to answer.
pub async fn start_engine(exe: &Path, wait: Duration) -> Result<StartResult, ProcError> {
    if let Ok(status) = current_status().await {
        return Ok(StartResult {
            already_running: true,
            status,
        });
    }
    if !exe.is_file() {
        return Err(ProcError {
            code: "engine_not_found",
            message: format!("2logit-engine.exe was not found at {}", exe.display()),
        });
    }
    spawn_detached(exe).map_err(|e| ProcError {
        code: "engine_start_failed",
        message: format!("could not launch the engine: {e}"),
    })?;
    match poll_until(wait, POLL_INTERVAL, || async {
        current_status().await.ok()
    })
    .await
    {
        Some(status) => Ok(StartResult {
            already_running: false,
            status,
        }),
        None => Err(ProcError {
            code: "engine_start_timeout",
            message: format!(
                "the engine was launched but did not answer within {} seconds; \
                 see the log folder for details",
                wait.as_secs()
            ),
        }),
    }
}

/// Ask the engine to shut down, then wait up to `wait` until its pipe is gone.
/// Returns whether it is gone. `EngineNotRunning` comes back as an `IpcError`.
pub async fn stop_engine(wait: Duration) -> Result<bool, IpcError> {
    Client::connect_current_user().await?.shutdown().await?;
    let gone = poll_until(wait, POLL_INTERVAL, || async {
        matches!(
            Client::connect_current_user().await,
            Err(IpcError::EngineNotRunning)
        )
        .then_some(())
    })
    .await;
    Ok(gone.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn poll_until_returns_first_success() {
        let calls = AtomicU32::new(0);
        let got = rt().block_on(poll_until(
            Duration::from_secs(5),
            Duration::from_millis(1),
            || async {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                (n == 3).then_some(n)
            },
        ));
        assert_eq!(got, Some(3));
    }

    #[test]
    fn poll_until_gives_up_after_the_deadline() {
        let calls = AtomicU32::new(0);
        let got: Option<()> = rt().block_on(poll_until(
            Duration::from_millis(30),
            Duration::from_millis(5),
            || async {
                calls.fetch_add(1, Ordering::SeqCst);
                None
            },
        ));
        assert_eq!(got, None);
        assert!(calls.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn poll_until_runs_the_probe_once_even_with_zero_wait() {
        let got = rt().block_on(poll_until(
            Duration::ZERO,
            Duration::from_millis(1),
            || async { Some(1) },
        ));
        assert_eq!(got, Some(1));
    }

    #[test]
    fn spawning_a_missing_exe_fails() {
        assert!(spawn_detached(Path::new(r"C:\definitely\missing\2logit-engine.exe")).is_err());
    }

    #[test]
    fn spawn_detached_runs_a_process_without_a_window() {
        // whoami.exe prints to a console we do not give it and exits at once.
        let exe = Path::new(r"C:\Windows\System32\whoami.exe");
        if !exe.is_file() {
            return;
        }
        let pid = spawn_detached(exe).expect("spawn");
        assert!(pid > 0);
    }

    /// Full start -> status -> stop cycle against the real engine binary built
    /// in the same target directory. Ignored by default because it needs a
    /// quiet machine (no running engine of this user) and writes engine state;
    /// run manually with `TWOLOGIT_HOME` pointing at a temp dir:
    /// `cargo test -p twologit-dashboard -- --ignored engine_start_stop_cycle`
    #[test]
    #[ignore]
    fn engine_start_stop_cycle() {
        let exe = std::env::current_exe()
            .unwrap()
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .join("2logit-engine.exe");
        assert!(exe.is_file(), "build the engine first: {}", exe.display());
        assert!(
            std::env::var_os("TWOLOGIT_HOME").is_some(),
            "set TWOLOGIT_HOME to a temp dir"
        );
        rt().block_on(async {
            assert!(
                current_status().await.is_err(),
                "an engine is already running"
            );

            let started = start_engine(&exe, START_WAIT).await.expect("start");
            assert!(!started.already_running);

            let again = start_engine(&exe, START_WAIT).await.expect("start again");
            assert!(again.already_running);
            assert_eq!(again.status.pid, started.status.pid);

            assert!(stop_engine(STOP_WAIT).await.expect("stop"));
            assert!(matches!(
                stop_engine(STOP_WAIT).await,
                Err(IpcError::EngineNotRunning)
            ));
        });
    }
}
