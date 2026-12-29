//! `2logit-engine.exe --setup-stop <engine exe>...`: what the installer and
//! the uninstaller run (from their own temporary copy of the program) before
//! they replace or remove an installed engine.
//!
//! Stops the engine running from one of the given files through its normal
//! shutdown request, so open entries are saved, and waits until its process
//! has ended and the files can be replaced. Never ends a process by force and
//! never stops an engine running from another place. Uses no log, no data
//! folder and no settings.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::core::PWSTR;

pub const STOP_FLAG: &str = "--setup-stop";
/// `2logit-engine.exe --setup-backup`: what the dashboard runs before it
/// installs an update. Copies the database, whether an engine runs or not.
pub const BACKUP_FLAG: &str = "--setup-backup";
/// Exit code of [`BACKUP_FLAG`] when the disk is full.
pub const BACKUP_DISK_FULL: u8 = 3;

pub fn back_up() -> ExitCode {
    let copied = twologit_core::AppPaths::resolve().is_ok_and(|paths| {
        match twologit_storage::back_up_before_app_update(
            &paths.database_path(),
            twologit_storage::clock::system_now_ms(),
        ) {
            Ok(_) => true,
            Err(twologit_storage::Error::Backup(e)) if e == "DiskFull" => {
                std::process::exit(BACKUP_DISK_FULL.into())
            }
            Err(_) => false,
        }
    });
    if copied {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Normally it takes well under a second; a running import, a slow disk or a
/// virus scanner can need longer.
const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(150);

/// The exit code tells the installer (`installer-hooks.nsh`) what happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// No engine was running from these files.
    NotRunning = 0,
    /// A file is still in use: nothing may be replaced.
    StillInUse = 1,
    /// The engine saved its entries and ended.
    Stopped = 10,
}

pub fn run(engines: &[OsString]) -> ExitCode {
    let engines: Vec<PathBuf> = engines.iter().map(PathBuf::from).collect();
    let outcome = match twologit_ipc::pipe_name_for_current_user() {
        Ok(pipe) => stop(&engines, &pipe, WAIT),
        Err(_) if engines.iter().any(|e| in_use(e)) => Outcome::StillInUse,
        Err(_) => Outcome::NotRunning,
    };
    ExitCode::from(outcome as u8)
}

pub fn stop(engines: &[PathBuf], pipe: &str, wait: Duration) -> Outcome {
    let deadline = Instant::now() + wait;
    let mut stopped = false;
    loop {
        if !engines.iter().any(|e| in_use(e)) {
            return if stopped {
                Outcome::Stopped
            } else {
                Outcome::NotRunning
            };
        }
        // Not (yet, or any more) on the pipe: it may be starting or ending.
        if !stopped && let Some(process) = request_stop(engines, pipe) {
            stopped = process.ended_within(deadline.saturating_duration_since(Instant::now()));
        }
        if Instant::now() >= deadline {
            return Outcome::StillInUse;
        }
        std::thread::sleep(POLL);
    }
}

/// Windows refuses to open the file of a running program for writing.
fn in_use(file: &Path) -> bool {
    match std::fs::OpenOptions::new().write(true).open(file) {
        Ok(_) => false,
        Err(e) => !matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidFilename
        ),
    }
}

/// Ask the engine on `pipe` to stop if it runs from one of `engines`.
fn request_stop(engines: &[PathBuf], pipe: &str) -> Option<Process> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let mut target = None;
    let asked = runtime.block_on(twologit_ipc::shut_down_any_version(pipe, |pid| {
        // Opened before the request, so that the id cannot be reused.
        target = Process::open(pid).filter(|p| p.runs_one_of(engines));
        target.is_some()
    }));
    // Without an answer it may still have understood; the caller asks again.
    if matches!(asked, Ok(true)) {
        target
    } else {
        None
    }
}

struct Process(HANDLE);

impl Process {
    fn open(pid: u32) -> Option<Self> {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        // SAFETY: plain call; the handle is closed on drop.
        unsafe { OpenProcess(access, false, pid) }.ok().map(Self)
    }

    fn runs_one_of(&self, engines: &[PathBuf]) -> bool {
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` is valid for `len` characters.
        let known = unsafe {
            QueryFullProcessImageNameW(
                self.0,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        };
        if known.is_err() {
            return false;
        }
        let image = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
        engines.iter().any(|engine| same_file(engine, &image))
    }

    fn ended_within(&self, wait: Duration) -> bool {
        // SAFETY: valid handle with SYNCHRONIZE access.
        unsafe { WaitForSingleObject(self.0, wait.as_millis() as u32) == WAIT_OBJECT_0 }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: opened by us, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy()),
        _ => false,
    }
}
