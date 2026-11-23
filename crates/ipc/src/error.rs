use crate::protocol::ErrorCode;

pub type Result<T> = std::result::Result<T, IpcError>;

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("the 2LogIt engine is not running")]
    EngineNotRunning,

    #[error("another process already owns the engine pipe")]
    PipeInUse,

    /// The process serving the engine pipe is not running as the current
    /// user, or its identity could not be established (fail closed).
    #[error("refusing to talk to the engine pipe: {0}")]
    UntrustedServer(String),

    #[error(
        "IPC protocol mismatch: this program speaks version {ours}, the engine {}",
        describe_version(*.engine)
    )]
    ProtocolMismatch {
        ours: u32,
        /// The engine's version, if it reported one.
        engine: Option<u32>,
    },

    #[error("frame of {len} bytes exceeds the {max} byte limit")]
    FrameTooLarge { len: usize, max: usize },

    #[error("malformed message: {0}")]
    Malformed(#[from] serde_json::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("timed out waiting for the engine")]
    Timeout,

    #[error("unexpected reply from the engine: {0}")]
    Unexpected(String),

    #[error("engine returned an error ({code:?}): {message}")]
    Remote { code: ErrorCode, message: String },

    #[error("Windows API call failed: {0}")]
    Os(String),
}

fn describe_version(v: Option<u32>) -> String {
    match v {
        Some(v) => format!("speaks version {v}"),
        None => "did not say which version it speaks".to_owned(),
    }
}
