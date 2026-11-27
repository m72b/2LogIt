// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod engine_proc;
mod single_instance;

use std::path::PathBuf;

use autostart::{Autostart, AutostartError, Info as AutostartInfo, Keys};
use engine_proc::{ProcError, StartResult};
use serde::Serialize;
use twologit_ipc::model::{
    CandidateAnswer, CategoryRecord, DbInfo, DeviceRecord, GameCandidateRecord, GameLobbyStatus,
    GameQuery, GameSummary, GamesDaily, GamesDailyQuery, GamesSettings, MediaDaily,
    MediaDailyQuery, MediaSessionRecord, MediaSessionsQuery, MediaSettings, MediaStatus, Page,
    Settings, SourceRecord, SpanDetail, SpanQuery, SpanRecord, SubjectQuery, SubjectRecord, Totals,
    TotalsQuery,
};
use twologit_ipc::{Client, EngineStatus, ErrorCode, IpcError};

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
            IpcError::Remote { code, .. } => match code {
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

/// Exclude (or re-include) a subject: the engine stops recording it and hides
/// its history from totals while excluded.
#[tauri::command]
async fn set_subject_excluded(subject_id: i64, excluded: bool) -> CmdResult<SubjectRecord> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.set_subject_excluded(subject_id, excluded).await?)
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

/// Apply a Game Lobby sync that the mass-change guard held back.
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

/// All four fields; a port outside 1024..=65535 is `bad_request`.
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
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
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
            set_subject_excluded,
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
            initial_view
        ])
        .run(tauri::generate_context!())
        .expect("error while running the 2LogIt dashboard");
}

#[cfg(test)]
mod tests {
    use super::{parse_view, uri_view};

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
