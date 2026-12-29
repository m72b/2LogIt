//! Updates of the installed app (Settings > General > Updates).
//!
//! The Tauri updater plugin does the work; it is driven only from here, and
//! the page has no permission to call it. The release information
//! (`latest.json`) comes over HTTPS from this app's GitHub releases. It is not
//! signed itself, so nothing in it is trusted: the installer must carry a
//! signature made with the key in `tauri.conf.json` for exactly the announced
//! version (`requireSignedVersion`), that version must be newer than this one,
//! the installer must be a file of that very release, redirects may only lead
//! to GitHub, and the release notes become short plain text.
//!
//! Installing: download and check, copy the database (`--setup-backup`), then
//! start the installer, which stops the engine cleanly, replaces the programs
//! and starts both again (`installer-hooks.nsh`). Until the installer starts,
//! nothing has changed and recording goes on.
//!
//! Nothing goes online before the user presses "Check for updates" or agreed
//! to the daily check. A check sends no history and no identifier.

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::{AppHandle, Runtime, State};
use tauri_plugin_updater::{Error as UpdaterError, Update, UpdaterExt};
use updater_http::Url;
use updater_http::redirect::Policy;

use crate::autostart::{read_dword, read_string, write_dword, write_string};
use crate::{CmdResult, CommandError, engine_exe};

/// For fetching the release information.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// For connecting and for each read; a slow download as a whole has no limit.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REDIRECTS: usize = 5;
/// The installer has about 6 MB.
const MAX_INSTALLER_BYTES: u64 = 100 * 1024 * 1024;
const MAX_NOTES_CHARS: usize = 4000;
const DAY_SECS: u64 = 24 * 60 * 60;
/// Copying even a very large database takes less.
const COPY_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Exit code of the engine's `--setup-backup` when the disk is full.
const COPY_DISK_FULL: i32 = 3;

// ---------------------------------------------------------------- settings

/// The user's choice and the time of the last check, below `HKCU`. Kept out
/// of the page's own storage.
struct Preferences {
    key: String,
}

const AUTO_NAME: &str = "UpdateCheckDaily";
const LAST_NAME: &str = "UpdateLastCheck";

impl Preferences {
    fn production() -> Self {
        Self {
            key: r"Software\2LogIt".into(),
        }
    }

    /// `None`: not asked yet.
    fn daily(&self) -> Option<bool> {
        read_dword(&self.key, AUTO_NAME)
            .ok()
            .flatten()
            .map(|v| v == 1)
    }

    fn set_daily(&self, on: bool) -> CmdResult<()> {
        Ok(write_dword(&self.key, AUTO_NAME, on.into())?)
    }

    fn last_check(&self) -> Option<u64> {
        read_string(&self.key, LAST_NAME)
            .ok()
            .flatten()?
            .parse()
            .ok()
    }

    fn set_last_check(&self, now: u64) {
        let _ = write_string(&self.key, LAST_NAME, &now.to_string());
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Once a day, and only if the user agreed. A last check in the future means
/// that the clock was set back.
fn check_is_due(daily: Option<bool>, last: Option<u64>, now: u64) -> bool {
    daily == Some(true) && last.is_none_or(|last| last > now || now - last >= DAY_SECS)
}

// ---------------------------------------------------------------- state

#[derive(Default)]
pub struct Updates {
    /// Held during a check or an installation.
    busy: tokio::sync::Mutex<()>,
    /// What the last check found.
    found: Mutex<Option<Update>>,
    progress: Mutex<Progress>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Progress {
    phase: Phase,
    downloaded: u64,
    total: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Idle,
    Downloading,
    Copying,
    Installing,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Back to idle however an installation ends.
struct Resting<'a>(&'a Updates);

impl Drop for Resting<'_> {
    fn drop(&mut self) {
        *lock(&self.0.progress) = Progress::default();
    }
}

// ---------------------------------------------------------------- commands

#[derive(Serialize)]
pub struct Status {
    version: String,
    /// This build can update itself.
    available: bool,
    /// The daily check; `None`: not asked yet.
    daily: Option<bool>,
    found: Option<Found>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Found {
    version: String,
    /// Plain text, never markup.
    notes: Option<String>,
}

impl Found {
    fn of(update: &Update) -> Self {
        Self {
            version: update.version.clone(),
            notes: update.body.as_deref().and_then(plain_notes),
        }
    }
}

/// Whether this build has a signing key to check updates with. Builds for
/// development never update themselves.
fn is_set_up<R: Runtime>(app: &AppHandle<R>) -> bool {
    !cfg!(debug_assertions)
        && app
            .config()
            .plugins
            .0
            .get("updater")
            .and_then(|u| u["pubkey"].as_str())
            .is_some_and(|key| !key.trim().is_empty())
}

#[tauri::command]
pub fn update_status(app: AppHandle, updates: State<'_, Updates>) -> Status {
    Status {
        version: app.package_info().version.to_string(),
        available: is_set_up(&app),
        daily: Preferences::production().daily(),
        found: lock(&updates.found).as_ref().map(Found::of),
    }
}

/// The user's answer to "Check for updates every day?".
#[tauri::command]
pub fn set_update_check(daily: bool) -> CmdResult<()> {
    Preferences::production().set_daily(daily)
}

/// The user pressed "Check for updates". `None`: nothing newer.
#[tauri::command]
pub async fn update_check(app: AppHandle, updates: State<'_, Updates>) -> CmdResult<Option<Found>> {
    if !is_set_up(&app) {
        return Err(Failure::NotSetUp.into());
    }
    let _busy = updates.busy.try_lock().map_err(|_| Failure::Busy)?;
    Ok(run_check(&app, &updates).await?)
}

/// The daily check when the dashboard opens. Quiet: `None` also when it is
/// not due, not wanted or failed.
#[tauri::command]
pub async fn update_check_daily(
    app: AppHandle,
    updates: State<'_, Updates>,
) -> CmdResult<Option<Found>> {
    let p = Preferences::production();
    if !is_set_up(&app) || !check_is_due(p.daily(), p.last_check(), now_secs()) {
        return Ok(None);
    }
    let Ok(_busy) = updates.busy.try_lock() else {
        return Ok(None);
    };
    Ok(run_check(&app, &updates).await.unwrap_or(None))
}

async fn run_check(app: &AppHandle, updates: &Updates) -> Result<Option<Found>, Failure> {
    let result = check(app, &Source::github()).await;
    if !matches!(result, Err(Failure::Offline | Failure::TimedOut)) {
        Preferences::production().set_last_check(now_secs());
    }
    let mut found = lock(&updates.found);
    *found = None;
    *found = result?;
    Ok(found.as_ref().map(Found::of))
}

fn chosen(found: Option<Update>, version: &str) -> Result<Update, Failure> {
    found
        .filter(|update| update.version == version)
        .ok_or(Failure::NothingFound)
}

#[tauri::command]
pub fn update_progress(updates: State<'_, Updates>) -> Progress {
    *lock(&updates.progress)
}

/// Install what the last check found, if it still is the `version` the user
/// saw. On success this never returns: the installer is started and the
/// dashboard ends.
#[tauri::command]
pub async fn update_install(
    app: AppHandle,
    updates: State<'_, Updates>,
    version: String,
) -> CmdResult<()> {
    if !is_set_up(&app) {
        return Err(Failure::NotSetUp.into());
    }
    let _busy = updates.busy.try_lock().map_err(|_| Failure::Busy)?;
    let update = chosen(lock(&updates.found).clone(), &version)?;
    let _resting = Resting(&updates);
    let show = |progress| *lock(&updates.progress) = progress;

    let installer = download(&update, MAX_INSTALLER_BYTES, |downloaded, total| {
        show(Progress {
            phase: Phase::Downloading,
            downloaded,
            total,
        });
    })
    .await?;

    let phase = |phase| Progress {
        phase,
        ..Progress::default()
    };
    show(phase(Phase::Copying));
    let engine = engine_exe()?;
    tauri::async_runtime::spawn_blocking(move || copy_database(&engine, COPY_LIMIT))
        .await
        .map_err(|_| Failure::Copy)??;

    show(phase(Phase::Installing));
    // Checks the signature once more, starts the installer and ends this
    // process.
    update.install(&installer).map_err(|e| describe(&e))?;
    Ok(())
}

// ---------------------------------------------------------------- checking

/// Where releases come from. A value so that tests can use a server of their
/// own; the app only has [`Source::github`].
struct Source {
    latest: &'static str,
    /// Start of the address of every file of every release, before the tag.
    files: String,
    may_redirect_to: fn(&Url) -> bool,
}

impl Source {
    fn github() -> Self {
        Self {
            latest: "https://github.com/m72b/2LogIt/releases/latest/download/latest.json",
            files: "https://github.com/m72b/2LogIt/releases/download/".into(),
            may_redirect_to: is_github,
        }
    }

    /// Whether `url` is a file of the release of `version`.
    fn has(&self, url: &Url, version: &str) -> bool {
        // Compared as parsed, so `..` is already resolved.
        url.as_str()
            .strip_prefix(&format!("{}v{version}/", self.files))
            .is_some_and(|file| {
                !file.is_empty()
                    && file
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
    }
}

/// GitHub serves release files from `*.githubusercontent.com`.
fn is_github(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .host_str()
            .is_some_and(|h| h == "github.com" || h.ends_with(".githubusercontent.com"))
}

async fn check<R: Runtime>(app: &AppHandle<R>, source: &Source) -> Result<Option<Update>, Failure> {
    let may_redirect_to = source.may_redirect_to;
    let latest = Url::parse(source.latest).map_err(|_| Failure::BadAnswer)?;
    let updater = app
        .updater_builder()
        .endpoints(vec![latest])
        .map_err(|e| describe(&e))?
        .version_comparator(|current, release| {
            // Same versions, older ones and mere build numbers are no updates.
            release.version.cmp_precedence(&current).is_gt()
        })
        // Never hand our own command line to the installer, as the plugin does by
        // default: a `2logit:` link can put anything in it, and the installer
        // reads quotes differently and would take parts of it for its own
        // options. `/R` alone opens the dashboard again.
        .restart_after_install(false)
        .installer_arg("/R")
        .timeout(CHECK_TIMEOUT)
        .configure_client(move |client| {
            client
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT)
                .redirect(Policy::custom(move |hop| {
                    if hop.previous().len() <= MAX_REDIRECTS && may_redirect_to(hop.url()) {
                        hop.follow()
                    } else {
                        hop.error("not a trusted address")
                    }
                }))
        })
        .build()
        .map_err(|e| describe(&e))?;
    let Some(mut update) = updater.check().await.map_err(|e| describe(&e))? else {
        return Ok(None);
    };
    if !source.has(&update.download_url, &update.version) {
        return Err(Failure::Untrusted);
    }
    update.timeout = None;
    Ok(Some(update))
}

/// The installer, after its signature was checked.
async fn download(
    update: &Update,
    limit: u64,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, Failure> {
    let too_large = tokio::sync::Notify::new();
    let mut downloaded = 0u64;
    let transfer = update.download(
        |chunk, total| {
            downloaded += chunk as u64;
            if downloaded > limit || total.is_some_and(|t| t > limit) {
                too_large.notify_one();
            } else {
                progress(downloaded, total);
            }
        },
        || {},
    );
    tokio::pin!(transfer);
    // Looked at first, so an endless answer stops at the next piece.
    let done = tokio::select! {
        biased;
        () = too_large.notified() => return Err(Failure::TooLarge),
        done = &mut transfer => done.map_err(|e| describe(&e))?,
    };
    if done.len() as u64 > limit {
        return Err(Failure::TooLarge);
    }
    Ok(done)
}

/// Delete the installers of earlier updates, which the plugin leaves in the
/// temporary folder `temp`. One that is still running stays until next time.
pub fn remove_old_installers(temp: &Path) {
    let Ok(entries) = std::fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("2LogIt-")
            && name.contains("-updater-")
            && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Have the installed engine program copy the database, whether an engine is
/// running or not.
fn copy_database(engine: &Path, limit: Duration) -> Result<(), Failure> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;

    let mut copying = Command::new(engine)
        .arg("--setup-backup")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .map_err(|_| Failure::Copy)?;
    let start = Instant::now();
    loop {
        match copying.try_wait() {
            Ok(Some(done)) if done.success() => return Ok(()),
            Ok(Some(done)) if done.code() == Some(COPY_DISK_FULL) => return Err(Failure::DiskFull),
            Ok(None) if start.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(Some(_)) => return Err(Failure::Copy),
            _ => {
                // Only our own helper, which merely reads the database.
                let _ = copying.kill();
                let _ = copying.wait();
                return Err(Failure::Copy);
            }
        }
    }
}

/// The release notes as short plain text, without control characters or
/// characters that change the direction of text.
fn plain_notes(raw: &str) -> Option<String> {
    let text: String = raw
        .replace("\r\n", "\n")
        .chars()
        .filter(|&c| {
            c == '\n'
                || !(c.is_control()
                    || matches!(c, '\u{61C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        })
        .collect();
    let text = text.trim();
    if text.chars().count() <= MAX_NOTES_CHARS {
        return (!text.is_empty()).then(|| text.to_owned());
    }
    let cut: String = text.chars().take(MAX_NOTES_CHARS).collect();
    Some(format!("{}\u{2026}", cut.trim_end()))
}

// ---------------------------------------------------------------- failures

/// What went wrong, for the user. Never contains an address or a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    NotSetUp,
    Busy,
    NothingFound,
    Offline,
    TimedOut,
    NoRelease,
    BadAnswer,
    Untrusted,
    BadSignature,
    TooLarge,
    Download,
    DiskFull,
    Copy,
    Start,
}

impl Failure {
    fn message(self) -> &'static str {
        match self {
            Self::NotSetUp => "This version of 2LogIt cannot update itself.",
            Self::Busy => "2LogIt is already checking for or installing an update.",
            Self::NothingFound => "Something changed in the meantime. Check for updates again.",
            Self::Offline => "GitHub could not be reached. Check your internet connection.",
            Self::TimedOut => "GitHub took too long to answer. Try again later.",
            Self::NoRelease => "No release was found on GitHub.",
            Self::BadAnswer => "The release information on GitHub could not be read.",
            Self::Untrusted => {
                "The update would have come from an unexpected address. Nothing was installed."
            }
            Self::BadSignature => {
                "The update's signature is not valid for this version. Nothing was installed."
            }
            Self::TooLarge => "The update is far larger than expected. Nothing was installed.",
            Self::Download => "The update could not be downloaded. Nothing was installed.",
            Self::DiskFull => {
                "There is not enough free disk space for a copy of your history. Nothing was installed."
            }
            Self::Copy => "A copy of your history could not be made. Nothing was installed.",
            Self::Start => {
                "The installer could not be started. Nothing was installed. Close 2LogIt and open it again."
            }
        }
    }
}

impl From<Failure> for CommandError {
    fn from(f: Failure) -> Self {
        Self {
            code: "update_error",
            message: f.message().into(),
        }
    }
}

fn describe(error: &UpdaterError) -> Failure {
    match error {
        UpdaterError::Reqwest(e) if e.is_redirect() => Failure::Untrusted,
        UpdaterError::Reqwest(e) if e.is_timeout() => Failure::TimedOut,
        UpdaterError::Reqwest(e) if e.is_decode() => Failure::BadAnswer,
        UpdaterError::Reqwest(_) => Failure::Offline,
        UpdaterError::ReleaseNotFound => Failure::NoRelease,
        UpdaterError::Network(_) => Failure::Download,
        UpdaterError::Minisign(_)
        | UpdaterError::Base64(_)
        | UpdaterError::SignatureUtf8(_)
        | UpdaterError::SignedVersionMismatch { .. }
        | UpdaterError::MissingSignedVersion => Failure::BadSignature,
        UpdaterError::Io(_) | UpdaterError::TempDirNotFound => Failure::Start,
        _ => Failure::BadAnswer,
    }
}

#[cfg(test)]
#[path = "updates_tests.rs"]
mod tests;
