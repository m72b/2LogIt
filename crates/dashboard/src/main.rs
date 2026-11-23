// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Serialize;
use twologit_ipc::model::{
    CategoryRecord, DbInfo, DeviceRecord, Page, SourceRecord, SpanDetail, SpanQuery, SpanRecord,
    SubjectQuery, SubjectRecord, Totals, TotalsQuery,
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
    ];
    let v = std::env::var("TWOLOGIT_DASHBOARD_VIEW").ok()?;
    let v = v.trim().to_ascii_lowercase();
    // `spans:<id>` also opens that span's detail panel.
    let base = v.split(':').next().unwrap_or("");
    VIEWS.contains(&base).then_some(v)
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            engine_status,
            db_info,
            list_devices,
            list_sources,
            list_categories,
            list_subjects,
            list_spans,
            get_span,
            get_totals,
            initial_view
        ])
        .run(tauri::generate_context!())
        .expect("error while running the 2LogIt dashboard");
}
