// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod engine_proc;

use std::path::PathBuf;

use autostart::{Autostart, AutostartError, Info as AutostartInfo, Keys};
use engine_proc::{ProcError, StartResult};
use serde::Serialize;
use twologit_ipc::model::{
    CategoryRecord, DbInfo, DeviceRecord, Page, Settings, SourceRecord, SpanDetail, SpanQuery,
    SpanRecord, SubjectQuery, SubjectRecord, Totals, TotalsQuery,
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

/// Developer aid: `TWOLOGIT_DASHBOARD_VIEW` picks the view shown at startup
/// (used to capture screenshots). Only known view names are passed on.
#[tauri::command]
fn initial_view() -> Option<String> {
    const VIEWS: &[&str] = &[
        "overview",
        "totals",
        "spans",
        "subjects",
        "devices",
        "sources",
        "categories",
        "settings",
    ];
    let v = std::env::var("TWOLOGIT_DASHBOARD_VIEW").ok()?;
    let v = v.trim().to_ascii_lowercase();
    // `spans:<id>` also opens that span's detail panel.
    let base = v.split(':').next().unwrap_or("");
    VIEWS.contains(&base).then_some(v)
}

fn main() {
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
            initial_view
        ])
        .run(tauri::generate_context!())
        .expect("error while running the 2LogIt dashboard");
}
