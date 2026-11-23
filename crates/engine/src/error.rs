pub type Result<T> = std::result::Result<T, EngineError>;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Core(#[from] twologit_core::Error),

    #[error("storage: {0}")]
    Storage(#[from] twologit_storage::Error),

    #[error("ipc: {0}")]
    Ipc(#[from] twologit_ipc::IpcError),

    /// The pipe name is taken and its server was not shown to be foreign,
    /// but it did not answer as an engine either (busy, timed out, protocol
    /// error): possibly our own engine starting, stopping or hung.
    #[error("another process holds the engine pipe but did not answer as an engine: {0}")]
    PipeUnanswered(#[source] twologit_ipc::IpcError),

    #[error("could not create the single-instance lock: {0}")]
    InstanceLock(String),

    #[error("could not set up the session-end listener: {0}")]
    SessionWatch(String),

    #[error("could not start the async runtime: {0}")]
    Runtime(#[from] std::io::Error),

    #[error("could not start a worker thread: {0}")]
    Thread(#[source] std::io::Error),
}
