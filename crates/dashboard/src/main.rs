// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod artwork;
mod autostart;
mod books;
mod browser;
mod engine_proc;
mod file_dialog;
mod pictures;
mod single_instance;
mod stremio;
mod updates;

use std::path::PathBuf;

use autostart::{Autostart, AutostartError, Info as AutostartInfo, Keys};
use engine_proc::{ProcError, StartResult};
use serde::Serialize;
use twologit_ipc::model::SongCover;
use twologit_ipc::model::{ActivityDailyQuery, HistoryEdit, HistoryResult, ReportTotals};
use twologit_ipc::model::{
    Book, BookInput, BookQuery, Mark, MarkStatus, NextEpisodes, NextEpisodesQuery,
};
use twologit_ipc::model::{
    CandidateAnswer, CategoryRecord, DbInfo, DeviceRecord, GameCandidateRecord, GameLobbyStatus,
    GameQuery, GameSummary, GamesDaily, GamesDailyQuery, GamesSettings, MediaDaily,
    MediaDailyQuery, MediaSessionRecord, MediaSessionsQuery, MediaSettings, MediaStatus, Page,
    Settings, SourceRecord, SpanDetail, SpanQuery, SpanRecord, SubjectQuery, SubjectRecord, Totals,
    TotalsQuery,
};
use twologit_ipc::model::{CleanupPreview, CleanupResult};
use twologit_ipc::model::{ImportHint, ImportRecord, MediaViewsDaily, MediaViewsDailyQuery};
use twologit_ipc::model::{MediaLibraryQuery, MediaLibraryRow};
use twologit_ipc::model::{
    MediaServerKind, MediaServerRecord, MediaServerTest, PlexPin, PlexPinStatus, SecretString,
    StremioSettings, StremioStatus,
};
use twologit_ipc::model::{
    MusicServiceKind, MusicServiceRecord, MusicServiceTest, SpotifySignIn, SpotifySignInStatus,
    TraktSignIn, TraktSignInStatus, TraktStatus,
};
use twologit_ipc::model::{WebSettings, WebStatus};
use twologit_ipc::{AppPaths, Client, EngineStatus, ErrorCode, IpcError};

/// Error shape returned to the page: a stable `code` to branch on and a
/// human-readable `message` to show.
#[derive(Serialize)]
struct CommandError {
    code: &'static str,
    message: String,
}

impl From<IpcError> for CommandError {
    fn from(e: IpcError) -> Self {
        let code = match &e {
            IpcError::EngineNotRunning => "engine_not_running",
            IpcError::Timeout => "timeout",
            IpcError::Remote { code, message } => match code {
                ErrorCode::BadRequest if message == "malformed or unknown request" => {
                    "protocol_mismatch"
                }
                ErrorCode::NotFound => "not_found",
                ErrorCode::Unavailable => "unavailable",
                ErrorCode::ResponseTooLarge => "response_too_large",
                ErrorCode::BadRequest => "bad_request",
                ErrorCode::Conflict => "conflict",
                ErrorCode::Internal => "internal",
                _ => "engine_error",
            },
            IpcError::UntrustedServer(_) => "untrusted_engine",
            IpcError::ProtocolMismatch { .. } => "protocol_mismatch",
            _ => "ipc_error",
        };
        Self {
            code,
            message: e.to_string(),
        }
    }
}

type CmdResult<T> = Result<T, CommandError>;

/// Ask the engine for its status over the per-user named pipe.
#[tauri::command]
async fn engine_status() -> CmdResult<EngineStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.status().await?)
}

#[tauri::command]
async fn db_info() -> CmdResult<DbInfo> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.db_info().await?)
}

#[tauri::command]
async fn list_devices() -> CmdResult<Vec<DeviceRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.devices().await?)
}

#[tauri::command]
async fn list_sources() -> CmdResult<Vec<SourceRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.sources().await?)
}

#[tauri::command]
async fn list_categories() -> CmdResult<Vec<CategoryRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.categories().await?)
}

#[tauri::command]
async fn list_subjects(query: SubjectQuery) -> CmdResult<Page<SubjectRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.subjects(&query).await?)
}

#[tauri::command]
async fn list_spans(query: SpanQuery) -> CmdResult<Page<SpanRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.spans(&query).await?)
}

#[tauri::command]
async fn get_span(id: i64) -> CmdResult<SpanDetail> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.span(id).await?)
}

#[tauri::command]
async fn get_totals(query: TotalsQuery) -> CmdResult<Totals> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.totals(&query).await?)
}

#[tauri::command]
async fn report_totals(query: TotalsQuery) -> CmdResult<ReportTotals> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.report_totals(query).await?)
}

#[tauri::command]
async fn activity_daily(query: ActivityDailyQuery) -> CmdResult<Vec<i64>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.activity_daily(query).await?)
}

/// Exclude (or re-include) a subject: the engine stops recording it and hides
/// its history from totals while excluded.
#[tauri::command]
async fn set_subject_excluded(subject_id: i64, excluded: bool) -> CmdResult<SubjectRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.set_subject_excluded(subject_id, excluded).await?)
}

/// Corrections, hidden entries, names, categories and the user's own
/// activities; the engine validates every edit.
#[tauri::command]
async fn edit_history(edit: HistoryEdit) -> CmdResult<HistoryResult> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.edit_history(edit).await?)
}

#[tauri::command]
async fn get_settings() -> CmdResult<Settings> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.settings().await?)
}

/// Out-of-range values are rejected by the engine (`bad_request`).
#[tauri::command]
async fn set_settings(idle_threshold_secs: u32) -> CmdResult<Settings> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.set_settings(idle_threshold_secs).await?)
}

// ---- games (protocol 4) ----

/// Pending candidates (executables 2LogIt thinks may be games), newest first.
#[tauri::command]
async fn list_game_candidates() -> CmdResult<Vec<GameCandidateRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.game_candidates().await?)
}

/// Answer one candidate: a game (with a name), not a game, or the same as an
/// existing game. Errors: `not_found`, `conflict` (already answered),
/// `bad_request`.
#[tauri::command]
async fn answer_game_candidate(
    candidate_id: i64,
    answer: CandidateAnswer,
) -> CmdResult<GameCandidateRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.answer_game_candidate(candidate_id, answer).await?)
}

/// Turn an application subject into a game (optionally renaming it).
#[tauri::command]
async fn mark_as_game(subject_id: i64, name: Option<String>) -> CmdResult<SubjectRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.mark_as_game(subject_id, name).await?)
}

/// Stop treating a subject as a game; sessions recorded so far stay.
#[tauri::command]
async fn unmark_game(subject_id: i64) -> CmdResult<SubjectRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.unmark_game(subject_id).await?)
}

#[tauri::command]
async fn list_games(query: GameQuery) -> CmdResult<Page<GameSummary>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.games(&query).await?)
}

/// One row per game per local day (at most 400 days; `bad_request` beyond).
#[tauri::command]
async fn games_daily(query: GamesDailyQuery) -> CmdResult<GamesDaily> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.games_daily(&query).await?)
}

#[tauri::command]
async fn get_games_settings() -> CmdResult<GamesSettings> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.games_settings().await?)
}

/// Pick the game source (`{"source":"engine"|"gamelobby"}`). The page cannot
/// name the enum type directly, so the whole settings record is the argument.
#[tauri::command]
async fn set_games_settings(settings: GamesSettings) -> CmdResult<GamesSettings> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.set_games_settings(settings.source).await?)
}

#[tauri::command]
async fn gamelobby_status() -> CmdResult<GameLobbyStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.gamelobby_status().await?)
}

#[tauri::command]
async fn gamelobby_sync_now() -> CmdResult<GameLobbyStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.gamelobby_sync_now().await?)
}

/// Apply a GameLobbies sync that the mass-change guard held back.
#[tauri::command]
async fn gamelobby_accept_changes() -> CmdResult<GameLobbyStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.gamelobby_accept_changes().await?)
}

// ---- media (protocol 5) ----

/// One row per show / movie / video / artist per local day (at most 400
/// days; `bad_request` beyond).
#[tauri::command]
async fn media_daily(query: MediaDailyQuery) -> CmdResult<MediaDaily> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.media_daily(&query).await?)
}

/// The playback sessions of one show / movie / video / artist (or one item).
#[tauri::command]
async fn media_sessions(query: MediaSessionsQuery) -> CmdResult<Page<MediaSessionRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.media_sessions(&query).await?)
}

#[tauri::command]
async fn get_media_settings() -> CmdResult<MediaSettings> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.media_settings().await?)
}

/// All four fields, plus `song_covers` (optional: absent keeps the current
/// value; `false` deletes every kept cover); a port outside 1024..=65535 is
/// `bad_request`.
#[tauri::command]
async fn set_media_settings(settings: MediaSettings) -> CmdResult<MediaSettings> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.set_media_settings(settings).await?)
}

/// What the media provider sees right now (sources active, now playing).
#[tauri::command]
async fn media_status() -> CmdResult<MediaStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.media_status().await?)
}

/// The song cover of one `music_track` subject (protocol 10), or `null`:
/// `{mime, data_uri: "data:image/...;base64,...", source: "windows" |
/// "spotify", exportable}`. Only a data URI ever reaches the page (CSP
/// `img-src 'self' data:`). `exportable: false` (Spotify) covers may be
/// shown but never exported or saved.
#[tauri::command]
async fn song_cover(subject_id: i64) -> CmdResult<Option<SongCover>> {
    if subject_id <= 0 {
        return Err(CommandError {
            code: "bad_request",
            message: "the subject id must be positive".into(),
        });
    }
    let mut client = Client::connect_current_user().await?;
    let answer = client.song_covers(vec![subject_id]).await?;
    Ok(answer
        .items
        .into_iter()
        .find(|e| e.subject_id == subject_id)
        .and_then(|e| e.cover)
        .filter(|c| c.data_uri.starts_with(&format!("data:{};base64,", c.mime))))
}

// ---- media servers (protocol 6) ----

#[tauri::command]
async fn list_media_servers() -> CmdResult<Vec<MediaServerRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.media_servers().await?)
}

/// Add a Jellyfin or Plex server by address (`https` anywhere, `http` only
/// on this PC / the local network; checked by the engine).
#[tauri::command]
async fn add_media_server(
    kind: MediaServerKind,
    base_url: String,
    display_name: Option<String>,
) -> CmdResult<MediaServerRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client
        .add_media_server(kind, base_url, display_name)
        .await?)
}

/// Remove a server (its recorded playback stays); returns the remaining list.
#[tauri::command]
async fn remove_media_server(server_id: i64) -> CmdResult<Vec<MediaServerRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.remove_media_server(server_id).await?)
}

#[tauri::command]
async fn set_media_server_enabled(server_id: i64, enabled: bool) -> CmdResult<MediaServerRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.set_media_server_enabled(server_id, enabled).await?)
}

#[tauri::command]
async fn test_media_server(server_id: i64) -> CmdResult<MediaServerTest> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.test_media_server(server_id).await?)
}

/// The password goes to the engine once (zeroed after use) and is never stored.
#[tauri::command]
async fn jellyfin_sign_in(
    server_id: i64,
    username: String,
    password: SecretString,
) -> CmdResult<MediaServerRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client
        .jellyfin_sign_in(server_id, username, password)
        .await?)
}

/// The only page the dashboard opens for Plex: its PIN confirmation page.
const PLEX_AUTH_PREFIX: &str = "https://app.plex.tv/auth#?";

/// Whether `url` is a Plex PIN page we may hand to the browser: the fixed
/// prefix, then only query characters (no spaces, quotes or controls).
fn is_plex_auth_url(url: &str) -> bool {
    url.len() <= 512
        && url.starts_with(PLEX_AUTH_PREFIX)
        && url[PLEX_AUTH_PREFIX.len()..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~%&=".contains(&b))
}

fn open_in_browser(url: &str) -> bool {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, w};
    let url = HSTRING::from(url);
    // SAFETY: valid, NUL-terminated wide strings for the duration of the call.
    let result = unsafe { ShellExecuteW(None, w!("open"), &url, None, None, SW_SHOWNORMAL) };
    // ShellExecuteW returns a value > 32 on success.
    result.0 as usize > 32
}

/// Plex sign-in, step 1: create a PIN (engine, plex.tv) and open plex.tv's
/// confirmation page in the default browser. The page then polls
/// `plex_pin_poll` every 2 s. The URL comes from the engine and is checked
/// against the fixed Plex prefix; nothing from the page is opened.
#[tauri::command]
async fn plex_pin_start(server_id: i64) -> CmdResult<PlexPin> {
    let mut client = Client::connect_current_user().await?;
    let pin = client.plex_pin_start(server_id).await?;
    if !is_plex_auth_url(&pin.auth_url) || !open_in_browser(&pin.auth_url) {
        return Err(CommandError {
            code: "browser_error",
            message: "the Plex sign-in page could not be opened in the browser".into(),
        });
    }
    Ok(pin)
}

#[tauri::command]
async fn plex_pin_poll(server_id: i64, pin_id: i64) -> CmdResult<PlexPinStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.plex_pin_poll(server_id, pin_id).await?)
}

/// Fallback sign-in with a pasted Plex token (sent once, stored encrypted by
/// the engine).
#[tauri::command]
async fn plex_set_token(server_id: i64, token: SecretString) -> CmdResult<MediaServerRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.plex_set_token(server_id, token).await?)
}

#[tauri::command]
async fn media_server_sync_now(server_id: i64) -> CmdResult<MediaServerRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.media_server_sync_now(server_id).await?)
}

/// Apply a history sync the mass-change guard held back.
#[tauri::command]
async fn media_server_accept_changes(server_id: i64) -> CmdResult<MediaServerRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.media_server_accept_changes(server_id).await?)
}

#[tauri::command]
async fn media_server_status(server_id: i64) -> CmdResult<MediaServerRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.media_server_status(server_id).await?)
}

#[tauri::command]
async fn get_stremio_settings() -> CmdResult<StremioSettings> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.stremio_settings().await?)
}

/// All three fields; a port outside 1024..=65535 is `bad_request`.
#[tauri::command]
async fn set_stremio_settings(settings: StremioSettings) -> CmdResult<StremioSettings> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.set_stremio_settings(settings).await?)
}

#[tauri::command]
async fn stremio_status() -> CmdResult<StremioStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.stremio_status().await?)
}

// ---- website tracking (protocol 12) ----

fn browser_error(message: String) -> CommandError {
    CommandError {
        code: "browser_setup_error",
        message,
    }
}

fn browser_setup() -> CmdResult<browser::BrowserSetup> {
    let paths = AppPaths::resolve().map_err(|e| browser_error(e.to_string()))?;
    Ok(browser::BrowserSetup::new(paths.data_dir(), engine_exe()?))
}

#[tauri::command]
async fn get_web_settings() -> CmdResult<WebSettings> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.web_settings().await?)
}

/// The engine changes first (off means off whatever happens next). Turning it
/// on then writes the extension and lets browsers start the helper; turning it
/// off takes that away. Saving again repairs an incomplete setup. A `never`
/// entry that is not a site name is `bad_request`.
#[tauri::command]
async fn set_web_settings(settings: WebSettings) -> CmdResult<WebSettings> {
    let mut client = Client::connect_current_user().await?;
    let saved = client.set_web_settings(settings).await?;
    let setup = browser_setup()?;
    if saved.enabled {
        setup.enable().map_err(browser_error)?;
    } else {
        setup.disable().map_err(browser_error)?;
    }
    Ok(saved)
}

#[tauri::command]
async fn web_status() -> CmdResult<WebStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.web_status().await?)
}

/// Pause tracking for `minutes` from now; without them the pause ends.
#[tauri::command]
async fn set_pause(minutes: Option<u32>) -> CmdResult<EngineStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.set_pause(minutes).await?)
}

/// What "Clean up old entries" would delete now.
#[tauri::command]
async fn cleanup_preview() -> CmdResult<CleanupPreview> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.cleanup_preview().await?)
}

/// Copy the database, then delete the old entries the preview counted.
#[tauri::command]
async fn cleanup_run() -> CmdResult<CleanupResult> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.cleanup_run().await?)
}

/// Where the extension's files are, for the setup steps.
#[tauri::command]
fn web_setup_info() -> CmdResult<browser::Info> {
    browser_setup()?.info().map_err(browser_error)
}

/// Open the signed extension in Firefox, which asks whether to add it.
#[tauri::command]
async fn add_to_firefox() -> CmdResult<()> {
    // It reads and writes files: not on the window's own thread.
    tauri::async_runtime::spawn_blocking(|| {
        browser_setup()?.add_to_firefox().map_err(browser_error)
    })
    .await
    .map_err(|e| browser_error(e.to_string()))?
}

/// Open the extension's page of the Chrome Web Store in Chrome, Edge or Brave.
/// The page only names the browser; the address is fixed.
#[tauri::command]
async fn open_extension_store(browser: browser::StoreBrowser) -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(move || {
        browser_setup()?.open_store(browser).map_err(browser_error)
    })
    .await
    .map_err(|e| browser_error(e.to_string()))?
}

// ---- file imports (protocol 7) ----

/// The answer when none of the chosen files could be imported. A file that has
/// a problem says more than one that merely holds no history (most parts of a
/// split Takeout export hold only videos).
fn import_refusal(refusals: Vec<IpcError>) -> CommandError {
    let count = refusals.len();
    let problem = refusals.into_iter().reduce(|a, b| match a {
        IpcError::Remote {
            code: ErrorCode::NotFound,
            ..
        } => b,
        _ => a,
    });
    let mut error = CommandError::from(problem.unwrap_or(IpcError::Timeout));
    if count > 1 {
        error.message = if error.code == "not_found" {
            format!(
                "none of the {count} chosen files contains a YouTube watch history. Choose all \
                 parts of the export, and check that \"history\" was selected in Google Takeout"
            )
        } else {
            format!("in one of the {count} chosen files: {}", error.message)
        };
    }
    error
}

/// Pick a Spotify / YouTube history file in the Windows file dialog and
/// start importing it. Of several chosen files (the parts of a Takeout
/// export) the first one with a history is imported. The path goes from the dialog straight to the engine
/// and is never given to the page (so the page cannot make the engine read
/// any file it names). Returns `null` if the user closed the dialog.
#[tauri::command]
async fn import_pick_file(
    window: tauri::WebviewWindow,
    kind: Option<ImportHint>,
) -> CmdResult<Option<ImportRecord>> {
    /// Only one file dialog at a time (a second click while it is open).
    static DIALOG_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            DIALOG_OPEN.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    if DIALOG_OPEN.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Err(CommandError {
            code: "dialog_error",
            message: "the file dialog is already open".into(),
        });
    }
    let reset = Reset;
    let kind = kind.unwrap_or_default();
    let owner = window.hwnd().ok().map(|h| h.0 as isize);
    let picked = file_dialog::pick_history_files(owner, kind)
        .await
        .map_err(|message| CommandError {
            code: "dialog_error",
            message,
        });
    drop(reset);
    let picked = picked?;
    if picked.is_empty() {
        return Ok(None);
    }
    let mut client = Client::connect_current_user().await?;
    let mut refusals = Vec::new();
    for path in picked {
        match client.import_file(path, kind).await {
            Ok(import) => return Ok(Some(import)),
            Err(
                e @ IpcError::Remote {
                    code: ErrorCode::NotFound | ErrorCode::BadRequest,
                    ..
                },
            ) => refusals.push(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(import_refusal(refusals))
}

#[tauri::command]
async fn import_status(id: i64) -> CmdResult<ImportRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.import_status(id).await?)
}

#[tauri::command]
async fn list_imports() -> CmdResult<Vec<ImportRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.list_imports().await?)
}

#[tauri::command]
async fn cancel_import(id: i64) -> CmdResult<ImportRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.cancel_import(id).await?)
}

/// Deletes the import's plays that no other import contains (confirm in
/// the page first).
#[tauri::command]
async fn remove_import(id: i64) -> CmdResult<Vec<ImportRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.remove_import(id).await?)
}

#[tauri::command]
async fn import_accept_changes(id: i64) -> CmdResult<ImportRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.import_accept_changes(id).await?)
}

// ---- music services (protocol 8) ----

#[tauri::command]
async fn list_music_services() -> CmdResult<Vec<MusicServiceRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.music_services().await?)
}

/// Spotify: `client_id` (of the user's own Spotify app); Last.fm: `username`
/// and `api_key` (sent once, stored encrypted by the engine).
#[tauri::command]
async fn add_music_service(
    kind: MusicServiceKind,
    display_name: Option<String>,
    client_id: Option<String>,
    username: Option<String>,
    api_key: Option<SecretString>,
) -> CmdResult<MusicServiceRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client
        .add_music_service(kind, display_name, client_id, username, api_key)
        .await?)
}

/// Remove an account (its plays stay); returns the remaining list.
#[tauri::command]
async fn remove_music_service(service_id: i64) -> CmdResult<Vec<MusicServiceRecord>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.remove_music_service(service_id).await?)
}

#[tauri::command]
async fn set_music_service_enabled(
    service_id: i64,
    enabled: bool,
) -> CmdResult<MusicServiceRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client
        .set_music_service_enabled(service_id, enabled)
        .await?)
}

#[tauri::command]
async fn configure_music_service(
    service_id: i64,
    display_name: Option<String>,
    client_id: Option<String>,
    api_key: Option<SecretString>,
) -> CmdResult<MusicServiceRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client
        .configure_music_service(service_id, display_name, client_id, api_key)
        .await?)
}

/// The only page the dashboard opens for Spotify: its authorization page.
const SPOTIFY_AUTH_PREFIX: &str = "https://accounts.spotify.com/authorize?";
const TRAKT_AUTH_PREFIX: &str = "https://auth.trakt.tv/oauth/authorize?";

/// Whether `url` is Spotify's authorization page: the fixed prefix, then
/// only query characters (no spaces, quotes or controls).
fn is_spotify_auth_url(url: &str) -> bool {
    is_authorization_url(url, SPOTIFY_AUTH_PREFIX)
}

fn is_authorization_url(url: &str, prefix: &str) -> bool {
    url.len() <= 1024
        && url.strip_prefix(prefix).is_some_and(|query| {
            query
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~%&=".contains(&b))
        })
}

/// Spotify sign-in, step 1: the engine prepares the PKCE sign-in and
/// listens once on 127.0.0.1; this opens Spotify's authorization page in
/// the default browser. The page then polls `spotify_sign_in_poll` every
/// 1-2 s. The URL comes from the engine and is checked against the fixed
/// Spotify prefix; nothing from the page is opened.
#[tauri::command]
async fn spotify_sign_in_start(service_id: i64) -> CmdResult<SpotifySignIn> {
    let mut client = Client::connect_current_user().await?;
    let sign_in = client.spotify_sign_in_start(service_id).await?;
    if !is_spotify_auth_url(&sign_in.auth_url) || !open_in_browser(&sign_in.auth_url) {
        return Err(CommandError {
            code: "browser_error",
            message: "the Spotify sign-in page could not be opened in the browser".into(),
        });
    }
    Ok(sign_in)
}

#[tauri::command]
async fn spotify_sign_in_poll(service_id: i64, sign_in_id: i64) -> CmdResult<SpotifySignInStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.spotify_sign_in_poll(service_id, sign_in_id).await?)
}

#[tauri::command]
async fn trakt_status() -> CmdResult<TraktStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.trakt_status().await?)
}

#[tauri::command]
async fn trakt_sign_in_start(client_id: String) -> CmdResult<TraktSignIn> {
    let mut client = Client::connect_current_user().await?;
    let sign_in = client.trakt_sign_in_start(client_id).await?;
    if !is_authorization_url(&sign_in.auth_url, TRAKT_AUTH_PREFIX)
        || !open_in_browser(&sign_in.auth_url)
    {
        return Err(CommandError {
            code: "browser_error",
            message: "the Trakt sign-in page could not be opened in the browser".into(),
        });
    }
    Ok(sign_in)
}

#[tauri::command]
async fn trakt_sign_in_poll(sign_in_id: i64) -> CmdResult<TraktSignInStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.trakt_sign_in_poll(sign_in_id).await?)
}

#[tauri::command]
async fn trakt_sync_now() -> CmdResult<TraktStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.trakt_sync_now().await?)
}

#[tauri::command]
async fn trakt_disconnect() -> CmdResult<TraktStatus> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.trakt_disconnect().await?)
}

#[tauri::command]
async fn test_music_service(service_id: i64) -> CmdResult<MusicServiceTest> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.test_music_service(service_id).await?)
}

#[tauri::command]
async fn music_service_sync_now(service_id: i64) -> CmdResult<MusicServiceRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.music_service_sync_now(service_id).await?)
}

#[tauri::command]
async fn music_service_status(service_id: i64) -> CmdResult<MusicServiceRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.music_service_status(service_id).await?)
}

#[tauri::command]
async fn media_views_daily(query: MediaViewsDailyQuery) -> CmdResult<MediaViewsDaily> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.media_views_daily(&query).await?)
}

/// The media library (protocol 13): lifetime figures per show / movie /
/// artist / ..., or per episode / track of one.
#[tauri::command]
async fn list_media(query: MediaLibraryQuery) -> CmdResult<Page<MediaLibraryRow>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.list_media(&query).await?)
}

// ---- statuses, books, next episodes (protocol 16) ----

/// Replace the status and rating of a movie, show or game.
#[tauri::command]
async fn set_mark(
    subject_id: i64,
    status: Option<MarkStatus>,
    rating: Option<u8>,
) -> CmdResult<Mark> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.set_mark(subject_id, status, rating).await?)
}

#[tauri::command]
async fn list_books(query: BookQuery) -> CmdResult<Page<Book>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.list_books(query).await?)
}

#[tauri::command]
async fn get_book(id: i64) -> CmdResult<Book> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.get_book(id).await?)
}

/// Adds a book (`id` null) or replaces one; the engine checks every field.
#[tauri::command]
async fn save_book(id: Option<i64>, book: BookInput) -> CmdResult<Book> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.save_book(id, book).await?)
}

#[tauri::command]
async fn delete_book(id: i64) -> CmdResult<i64> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.delete_book(id).await?)
}

/// The next episodes of the shows in the user's Stremio calendar.
#[tauri::command]
async fn list_next_episodes(query: NextEpisodesQuery) -> CmdResult<NextEpisodes> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.list_next_episodes(query).await?)
}

impl From<AutostartError> for CommandError {
    fn from(e: AutostartError) -> Self {
        Self {
            code: "autostart_error",
            message: e.to_string(),
        }
    }
}

impl From<ProcError> for CommandError {
    fn from(e: ProcError) -> Self {
        Self {
            code: e.code,
            message: e.message,
        }
    }
}

/// The engine exe: `2logit-engine.exe` in this executable's own directory.
fn engine_exe() -> CmdResult<PathBuf> {
    let me = std::env::current_exe().map_err(|e| CommandError {
        code: "autostart_error",
        message: format!("cannot locate the dashboard executable: {e}"),
    })?;
    Ok(autostart::engine_path_next_to(&me))
}

fn autostart_for_this_install() -> CmdResult<Autostart> {
    Ok(Autostart::new(Keys::production(), engine_exe()?))
}

#[tauri::command]
fn autostart_status() -> CmdResult<AutostartInfo> {
    Ok(autostart_for_this_install()?.info()?)
}

/// The user's switch. Turning it on also re-enables an entry that Task Manager
/// had disabled (an explicit user action); turning it off removes the Run value.
#[tauri::command]
fn set_autostart(enabled: bool) -> CmdResult<AutostartInfo> {
    let a = autostart_for_this_install()?;
    a.set_enabled(enabled)?;
    Ok(a.info()?)
}

/// Rewrite the Run value with the engine path next to this dashboard.
#[tauri::command]
fn fix_autostart_path() -> CmdResult<AutostartInfo> {
    let a = autostart_for_this_install()?;
    a.fix_path()?;
    Ok(a.info()?)
}

/// Launch the engine detached and wait briefly for it to answer.
#[tauri::command]
async fn start_engine() -> CmdResult<StartResult> {
    Ok(engine_proc::start_engine(&engine_exe()?, engine_proc::START_WAIT).await?)
}

/// Ask the engine to shut down (tracking pauses until it is started again).
/// Returns whether it is gone by the time the call returns.
#[tauri::command]
async fn stop_engine() -> CmdResult<bool> {
    Ok(engine_proc::stop_engine(engine_proc::STOP_WAIT).await?)
}

/// The view to show at startup. `TWOLOGIT_DASHBOARD_VIEW` (a developer aid
/// used to capture screenshots) wins; otherwise a `2logit:<view>` URI argument
/// (the engine's toast registers `2logit:games`, Windows passes it as the
/// first argument). The argument is untrusted (any web page can launch the
/// `2logit:` URI), so only [`parse_view`]'s canonical output reaches the page.
#[tauri::command]
fn initial_view() -> Option<String> {
    if let Ok(v) = std::env::var("TWOLOGIT_DASHBOARD_VIEW")
        && let Some(view) = parse_view(&v)
    {
        return Some(view);
    }
    std::env::args()
        .skip(1)
        .find_map(|a| uri_view(&a).and_then(|v| parse_view(&v)))
}

/// An exact known view name, or `spans:<id>` with a positive integer id of at
/// most 18 digits (opens that span's detail panel). Returns the canonical
/// form; anything else -> `None`.
fn parse_view(v: &str) -> Option<String> {
    const VIEWS: &[&str] = &[
        "overview",
        "games",
        "media",
        "totals",
        "spans",
        "subjects",
        "devices",
        "sources",
        "categories",
        "settings",
    ];
    let v = v.trim().to_ascii_lowercase();
    if let Some(id) = v.strip_prefix("spans:") {
        let ok = (1..=18).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit());
        let n: i64 = if ok { id.parse().ok()? } else { return None };
        return (n > 0).then(|| format!("spans:{n}"));
    }
    VIEWS.contains(&v.as_str()).then_some(v)
}

/// `2logit:games`, `2logit://games/` -> `games`. Anything else -> `None`.
fn uri_view(arg: &str) -> Option<String> {
    let lower = arg.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("2logit:")?;
    let v = rest.trim_matches('/');
    (!v.is_empty()).then(|| v.to_owned())
}
fn main() {
    // A second launch (for example a toast click) brings the running
    // dashboard to the front and exits instead of opening another window.
    let _single_instance = match single_instance::acquire() {
        single_instance::Outcome::First(guard) => guard,
        single_instance::Outcome::AlreadyRunning => return,
    };
    // First launch: autostart is on by default (an installer will take over
    // this job later). A failure here must not keep the dashboard from opening.
    if let Ok(a) = autostart_for_this_install() {
        let _ = a.ensure_default();
    }
    if let Ok(setup) = browser_setup() {
        let _ = setup.refresh();
    }
    updates::remove_old_installers(&std::env::temp_dir());
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(updates::Updates::default())
        .invoke_handler(tauri::generate_handler![
            artwork::find_artwork,
            artwork::forget_pictures,
            artwork::calendar_album_cover,
            artwork::calendar_musicbrainz_releases,
            artwork::calendar_highlight_art,
            artwork::calendar_artist_photos,
            artwork::calendar_artist_choices,
            file_dialog::save_calendar_png,
            artwork::game_lobby_cover,
            artwork::running_app_icon,
            autostart_status,
            set_autostart,
            fix_autostart_path,
            start_engine,
            stop_engine,
            engine_status,
            db_info,
            list_devices,
            list_sources,
            list_categories,
            list_subjects,
            list_spans,
            get_span,
            get_totals,
            report_totals,
            activity_daily,
            set_subject_excluded,
            edit_history,
            get_settings,
            set_settings,
            list_game_candidates,
            answer_game_candidate,
            mark_as_game,
            unmark_game,
            list_games,
            games_daily,
            get_games_settings,
            set_games_settings,
            gamelobby_status,
            gamelobby_sync_now,
            gamelobby_accept_changes,
            media_daily,
            media_sessions,
            get_media_settings,
            set_media_settings,
            media_status,
            song_cover,
            list_media_servers,
            add_media_server,
            remove_media_server,
            set_media_server_enabled,
            test_media_server,
            jellyfin_sign_in,
            plex_pin_start,
            plex_pin_poll,
            plex_set_token,
            media_server_sync_now,
            media_server_accept_changes,
            media_server_status,
            get_stremio_settings,
            set_stremio_settings,
            stremio_status,
            get_web_settings,
            set_web_settings,
            web_status,
            web_setup_info,
            add_to_firefox,
            open_extension_store,
            set_pause,
            cleanup_preview,
            cleanup_run,
            import_pick_file,
            import_status,
            list_imports,
            cancel_import,
            remove_import,
            import_accept_changes,
            media_views_daily,
            list_media,
            set_mark,
            list_books,
            get_book,
            save_book,
            delete_book,
            list_next_episodes,
            stremio::add_to_stremio,
            books::search_books,
            books::book_cover,
            list_music_services,
            add_music_service,
            remove_music_service,
            set_music_service_enabled,
            configure_music_service,
            spotify_sign_in_start,
            spotify_sign_in_poll,
            test_music_service,
            music_service_sync_now,
            music_service_status,
            trakt_status,
            trakt_sign_in_start,
            trakt_sign_in_poll,
            trakt_sync_now,
            trakt_disconnect,
            updates::update_status,
            updates::set_update_check,
            updates::update_check,
            updates::update_check_daily,
            updates::update_progress,
            updates::update_install,
            initial_view
        ])
        .run(tauri::generate_context!())
        .expect("error while running the 2LogIt dashboard");
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_most_useful_reason_is_shown_when_no_file_could_be_imported() {
        use super::*;
        let refused = |code, message: &str| IpcError::Remote {
            code,
            message: message.into(),
        };
        let nothing = || refused(ErrorCode::NotFound, "no history in this ZIP");
        let e = import_refusal(vec![nothing()]);
        assert_eq!(e.code, "not_found");
        assert!(e.message.contains("no history in this ZIP"));
        let e = import_refusal(vec![nothing(), nothing()]);
        assert!(e.message.contains("none of the 2 chosen files"));
        let html = refused(ErrorCode::BadRequest, "the HTML version");
        let e = import_refusal(vec![nothing(), html, nothing()]);
        assert_eq!(e.code, "bad_request");
        assert!(e.message.contains("the HTML version"));
    }

    use super::{
        TRAKT_AUTH_PREFIX, is_authorization_url, is_plex_auth_url, is_spotify_auth_url, parse_view,
        uri_view,
    };

    #[test]
    fn only_trakt_authorization_pages_are_opened() {
        assert!(is_authorization_url(
            "https://auth.trakt.tv/oauth/authorize?client_id=abc&redirect_uri=http%3A%2F%2F127.0.0.1%3A47822%2F2logit%2Ftrakt%2Fcallback&code_challenge_method=S256",
            TRAKT_AUTH_PREFIX,
        ));
        for bad in [
            "https://auth.trakt.tv.evil.example/oauth/authorize?x=1",
            "http://auth.trakt.tv/oauth/authorize?x=1",
            "https://auth.trakt.tv/oauth/authorize?x=1 calc.exe",
            "https://auth.trakt.tv/oauth/token?x=1",
            "https://api.trakt.tv/oauth/authorize?x=1",
        ] {
            assert!(!is_authorization_url(bad, TRAKT_AUTH_PREFIX), "{bad}");
        }
    }

    #[test]
    fn only_spotify_authorization_pages_are_opened() {
        assert!(is_spotify_auth_url(
            "https://accounts.spotify.com/authorize?client_id=0123456789abcdef0123456789abcdef&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A50123%2F2logit%2Fspotify%2Fcallback&code_challenge_method=S256&code_challenge=abc-_x&state=s_t-1&scope=user-read-recently-played"
        ));
        for bad in [
            "https://accounts.spotify.com.evil.example/authorize?x=1",
            "http://accounts.spotify.com/authorize?x=1",
            "https://accounts.spotify.com/authorize?x=1 calc.exe",
            "https://accounts.spotify.com/authorize?x=\"1\"",
            "https://accounts.spotify.com/login?x=1",
            "file:///C:/Windows/System32/calc.exe",
        ] {
            assert!(!is_spotify_auth_url(bad), "{bad}");
        }
    }

    #[test]
    fn only_plex_pin_pages_are_opened() {
        assert!(is_plex_auth_url(
            "https://app.plex.tv/auth#?clientID=2logit-ab12&code=XYZ9&context%5Bdevice%5D%5Bproduct%5D=2LogIt"
        ));
        for bad in [
            "https://app.plex.tv.evil.example/auth#?code=1",
            "http://app.plex.tv/auth#?code=1",
            "https://app.plex.tv/auth#?code=1 calc.exe",
            "https://app.plex.tv/auth#?code=\"x\"",
            "file:///C:/Windows/System32/calc.exe",
            "https://app.plex.tv/other",
        ] {
            assert!(!is_plex_auth_url(bad), "{bad}");
        }
    }

    fn from_arg(a: &str) -> Option<String> {
        uri_view(a).and_then(|v| parse_view(&v))
    }

    #[test]
    fn uri_argument_to_view() {
        assert_eq!(from_arg("2logit:games").as_deref(), Some("games"));
        assert_eq!(from_arg("2logit://Games/").as_deref(), Some("games"));
        assert_eq!(from_arg("2logit:spans:42").as_deref(), Some("spans:42"));
        assert_eq!(from_arg("2logit:"), None);
        assert_eq!(from_arg("games"), None);
        assert_eq!(from_arg("other:games"), None);
    }

    #[test]
    fn view_names_are_exact() {
        assert_eq!(parse_view("settings").as_deref(), Some("settings"));
        assert_eq!(parse_view(" Overview ").as_deref(), Some("overview"));
        for bad in [
            "",
            "gamesx",
            "games:1",
            "games:<script>",
            "games --flag",
            "settings;calc",
            "../games",
            "games\n",
            "ga mes",
        ] {
            // trim() allows surrounding whitespace only
            let expect_ok = bad == "games\n";
            assert_eq!(parse_view(bad).is_some(), expect_ok, "{bad:?}");
        }
    }

    #[test]
    fn span_ids_are_strict_positive_integers() {
        assert_eq!(parse_view("spans:7").as_deref(), Some("spans:7"));
        assert_eq!(parse_view("spans:007").as_deref(), Some("spans:7"));
        assert_eq!(
            parse_view("spans:999999999999999999").as_deref(),
            Some("spans:999999999999999999")
        );
        for bad in [
            "spans:",
            "spans:0",
            "spans:-1",
            "spans:+1",
            "spans:1x",
            "spans:1.5",
            "spans: 1",
            "spans:1:2",
            "spans:1000000000000000000",
            "spans:99999999999999999999",
            "spans:\u{0661}",
        ] {
            assert_eq!(parse_view(bad), None, "{bad:?}");
        }
    }
}
