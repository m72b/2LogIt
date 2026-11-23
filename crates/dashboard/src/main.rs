// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Serialize;
use twologit_ipc::{Client, EngineStatus, IpcError};

/// Error shape returned to the page: a stable `code` to branch on and a
/// human-readable `message` to show.
#[derive(Serialize)]
struct CommandError {
    code: &'static str,
    message: String,
}

impl From<IpcError> for CommandError {
    fn from(e: IpcError) -> Self {
        let code = match e {
            IpcError::EngineNotRunning => "engine_not_running",
            IpcError::Timeout => "timeout",
            IpcError::Remote { .. } => "engine_error",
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

/// Ask the engine for its status over the per-user named pipe.
#[tauri::command]
async fn engine_status() -> Result<EngineStatus, CommandError> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.status().await?)
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![engine_status])
        .run(tauri::generate_context!())
        .expect("error while running the 2LogIt dashboard");
}
