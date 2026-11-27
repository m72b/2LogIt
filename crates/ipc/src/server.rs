use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions};
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};

use crate::error::{IpcError, Result};
use crate::frame::{encode, read_message, read_message_within, write_frame};
use crate::protocol::{
    Command, DataQuery, EngineStatus, ErrorCode, PROTOCOL_VERSION, Request, Response,
};
use crate::security::PipeSecurity;

const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CONNECTIONS: usize = 16;
/// A data query taking longer than this is answered with `unavailable`.
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// The future returned by [`EngineApi::query`].
pub type QueryFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// Per-connection deadlines enforced by the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerTimeouts {
    /// The client's `Hello` must arrive completely within this time.
    pub handshake: Duration,
    /// A greeted connection with no request for this long is closed.
    pub idle: Duration,
    /// Once the first byte of a frame has arrived, the rest must follow
    /// within this time. Also the deadline for writing each response: a
    /// client that stops reading is disconnected after this long.
    pub frame: Duration,
}

impl Default for ServerTimeouts {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(5),
            idle: Duration::from_secs(60),
            frame: Duration::from_secs(5),
        }
    }
}

/// What the server needs from the engine to answer requests.
pub trait EngineApi: Send + Sync + 'static {
    fn status(&self) -> EngineStatus;
    /// Engine version string for the handshake.
    fn version(&self) -> String;
    /// Answer a read-only data query with the matching response variant or
    /// a [`Response::Error`]. The work should not run on the IPC runtime
    /// thread (the engine hands it to a reader thread). The default answers
    /// `unavailable`.
    fn query(&self, query: DataQuery) -> QueryFuture {
        let _ = query;
        Box::pin(async { Response::error(ErrorCode::Unavailable, "this engine serves no data") })
    }
    /// Run a write / settings command (protocol 3) and answer with the
    /// matching response or a [`Response::Error`]. Like [`EngineApi::query`]
    /// the work should not run on the IPC thread, and it must complete
    /// (and stay consistent) even if the returned future is dropped, e.g.
    /// on the IPC timeout. The default answers `unavailable`.
    fn command(&self, command: Command) -> QueryFuture {
        let _ = command;
        Box::pin(async {
            Response::error(ErrorCode::Unavailable, "this engine accepts no commands")
        })
    }
}

/// The claimed first instance of the engine pipe, not yet serving.
///
/// Binding is separate from serving so the engine can claim the pipe name
/// before it touches config or the database: if another process owns the
/// name, start-up stops before any shared state is modified.
pub struct IpcListener {
    name: String,
    first: NamedPipeServer,
    security: PipeSecurity,
}

impl IpcListener {
    /// Create the first instance of `pipe_name` with
    /// `FILE_FLAG_FIRST_PIPE_INSTANCE`, failing with [`IpcError::PipeInUse`]
    /// if any process already has a pipe of that name. Must be called from
    /// within a tokio runtime.
    pub fn bind(pipe_name: &str) -> Result<Self> {
        let security = PipeSecurity::for_current_user()?;
        let first = create_instance(pipe_name, true, &security)?;
        Ok(Self {
            name: pipe_name.to_owned(),
            first,
            security,
        })
    }

    pub fn pipe_name(&self) -> &str {
        &self.name
    }
}

/// A running pipe server. Dropping it without calling [`IpcServer::stop`]
/// aborts the accept loop.
pub struct IpcServer {
    stop_tx: watch::Sender<bool>,
    shutdown_requested: Arc<Notify>,
    task: JoinHandle<()>,
}

impl IpcServer {
    /// Bind `pipe_name` and start serving with default timeouts. Must be
    /// called from within a tokio runtime.
    pub fn start(pipe_name: &str, api: Arc<dyn EngineApi>) -> Result<Self> {
        Ok(Self::serve(
            IpcListener::bind(pipe_name)?,
            api,
            ServerTimeouts::default(),
        ))
    }

    /// Start accepting clients on an already bound listener on the current
    /// runtime.
    pub fn serve(listener: IpcListener, api: Arc<dyn EngineApi>, timeouts: ServerTimeouts) -> Self {
        let (stop_tx, stop_rx) = watch::channel(false);
        let shutdown_requested = Arc::new(Notify::new());

        let task = tokio::spawn(accept_loop(
            listener,
            api,
            timeouts,
            shutdown_requested.clone(),
            stop_rx,
        ));
        tracing::info!("IPC server listening");
        Self {
            stop_tx,
            shutdown_requested,
            task,
        }
    }

    /// Resolves when a client sends `Shutdown`.
    pub async fn shutdown_requested(&self) {
        self.shutdown_requested.notified().await;
    }

    /// Stop accepting, let in-flight connections finish briefly, then close.
    pub async fn stop(mut self) {
        let _ = self.stop_tx.send(true);
        // Awaiting by reference keeps `self` intact; Drop's abort is then a no-op.
        if let Err(e) = (&mut self.task).await {
            tracing::warn!(error = %e, "IPC accept loop ended abnormally");
        }
        tracing::info!("IPC server stopped");
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn create_instance(name: &str, first: bool, security: &PipeSecurity) -> Result<NamedPipeServer> {
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .pipe_mode(PipeMode::Byte);
    // SAFETY: `security` outlives this call and holds a valid
    // SECURITY_ATTRIBUTES whose descriptor it owns.
    let server = unsafe { options.create_with_security_attributes_raw(name, security.as_raw()) };
    server.map_err(|e| {
        if first && e.kind() == std::io::ErrorKind::PermissionDenied {
            // ERROR_ACCESS_DENIED on the first instance means the name exists.
            IpcError::PipeInUse
        } else {
            IpcError::Io(e)
        }
    })
}

async fn accept_loop(
    listener: IpcListener,
    api: Arc<dyn EngineApi>,
    timeouts: ServerTimeouts,
    shutdown_requested: Arc<Notify>,
    mut stop: watch::Receiver<bool>,
) {
    let IpcListener {
        name,
        first: mut listener,
        security,
    } = listener;
    let mut connections = JoinSet::new();
    'accept: loop {
        tokio::select! {
            _ = stop.changed() => break,
            Some(finished) = connections.join_next(), if !connections.is_empty() => {
                if let Err(e) = finished {
                    tracing::warn!(error = %e, "IPC connection task failed");
                }
            }
            connected = listener.connect() => {
                if let Err(e) = connected {
                    tracing::warn!(error = %e, "IPC accept failed");
                    sleep(Duration::from_millis(100)).await;
                    continue;
                }
                // Replace the listener before serving so new clients are never
                // refused while this one is being handled.
                let next = loop {
                    match create_instance(&name, false, &security) {
                        Ok(next) => break next,
                        Err(e) => {
                            tracing::error!(error = %e, "could not create next pipe instance, retrying");
                            tokio::select! {
                                _ = sleep(Duration::from_secs(1)) => {}
                                _ = stop.changed() => break 'accept,
                            }
                        }
                    }
                };
                let client = std::mem::replace(&mut listener, next);
                if connections.len() >= MAX_CONNECTIONS {
                    tracing::warn!("too many IPC connections, rejecting one");
                    drop(client);
                } else {
                    let (api, shutdown_requested, stop) =
                        (api.clone(), shutdown_requested.clone(), stop.clone());
                    connections.spawn(async move {
                        let mut client = client;
                        let ending =
                            handle_connection(&mut client, api, timeouts, shutdown_requested, stop)
                                .await;
                        if ending == Ending::Abandoned {
                            // A write is still pending. Dropping the pipe does
                            // not cancel writes (it waits for them to drain),
                            // so a client that never reads would keep the
                            // instance open; disconnecting fails the write and
                            // discards the unread data.
                            if let Err(e) = client.disconnect() {
                                tracing::debug!(error = %e, "could not disconnect IPC client");
                            }
                        }
                    });
                }
            }
        }
    }

    drop(listener);
    let drain = async { while connections.join_next().await.is_some() {} };
    if timeout(DRAIN_TIMEOUT, drain).await.is_err() {
        connections.abort_all();
    }
}

fn error_response(code: ErrorCode, message: &str) -> Response {
    Response::error(code, message)
}

/// Answer one post-handshake request. Returns the response and whether the
/// engine should shut down.
async fn dispatch(api: &dyn EngineApi, request: Request) -> (Response, bool) {
    match request {
        Request::Ping => (Response::Pong, false),
        Request::GetStatus => (Response::Status(api.status()), false),
        Request::Shutdown => (Response::ShuttingDown, true),
        Request::Hello { .. } => (
            error_response(ErrorCode::BadRequest, "already greeted"),
            false,
        ),
        other => {
            let limit = if other.is_network() {
                crate::protocol::NETWORK_REQUEST_TIMEOUT
            } else {
                QUERY_TIMEOUT
            };
            let future = if let Some(query) = DataQuery::from_request(&other) {
                api.query(query)
            } else if let Some(command) = Command::from_request(&other) {
                api.command(command)
            } else {
                return (
                    error_response(ErrorCode::BadRequest, "unsupported request"),
                    false,
                );
            };
            match timeout(limit, future).await {
                Ok(response) => (response, false),
                Err(_) => (
                    error_response(ErrorCode::Unavailable, "the request timed out"),
                    false,
                ),
            }
        }
    }
}

/// How a connection ended, as far as unsent output is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// Nothing is left in flight; dropping the pipe closes it.
    Closed,
    /// A response write was abandoned (deadline passed or the server is
    /// stopping) and may still be pending; the pipe must be disconnected.
    Abandoned,
}

/// Outcome of [`write_within`].
enum Written {
    Done,
    /// The write failed; the connection is dead anyway.
    Failed,
    /// The write did not finish in time or the server is stopping.
    Abandoned,
}

/// Encode a response; one too large for a frame is replaced by a
/// `response_too_large` error so the client gets an answer.
fn encode_response(response: &Response) -> crate::error::Result<Vec<u8>> {
    match encode(response) {
        Err(IpcError::FrameTooLarge { len, max }) => {
            tracing::warn!(len, max, "IPC response too large; sent an error instead");
            encode(&error_response(
                ErrorCode::ResponseTooLarge,
                &format!(
                    "the response ({len} bytes) exceeds the {max} byte limit; request fewer items"
                ),
            ))
        }
        other => other,
    }
}

/// Write one response within `limit`, giving up early if the server stops.
async fn write_within<S>(
    stream: &mut S,
    response: &Response,
    limit: Duration,
    stop: &mut watch::Receiver<bool>,
) -> Written
where
    S: AsyncWrite + Unpin,
{
    let frame = match encode_response(response) {
        Ok(frame) => frame,
        Err(e) => {
            tracing::error!(error = %e, "could not encode an IPC response");
            return Written::Failed;
        }
    };
    tokio::select! {
        // Prefer a completed write over a simultaneous stop signal, so a reply
        // that was written is never reported as abandoned.
        biased;
        written = timeout(limit, write_frame(stream, &frame)) => match written {
            Ok(Ok(())) => Written::Done,
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "closing IPC connection after a failed write");
                Written::Failed
            }
            Err(_) => {
                tracing::debug!("closing IPC connection: client is not reading responses");
                Written::Abandoned
            }
        },
        _ = stop.changed() => Written::Abandoned,
    }
}

/// Map a final write (after which the connection closes) to how it ended.
fn ending_after(written: Written) -> Ending {
    match written {
        Written::Abandoned => Ending::Abandoned,
        Written::Done | Written::Failed => Ending::Closed,
    }
}

async fn handle_connection<S>(
    mut stream: S,
    api: Arc<dyn EngineApi>,
    timeouts: ServerTimeouts,
    shutdown_requested: Arc<Notify>,
    mut stop: watch::Receiver<bool>,
) -> Ending
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Handshake: the first message must be a Hello with our protocol version.
    match timeout(timeouts.handshake, read_message::<_, Request>(&mut stream)).await {
        Ok(Ok(Some(Request::Hello {
            protocol_version, ..
        }))) if protocol_version == PROTOCOL_VERSION => {
            let hello = Response::Hello {
                protocol_version: PROTOCOL_VERSION,
                engine_version: api.version(),
            };
            match write_within(&mut stream, &hello, timeouts.frame, &mut stop).await {
                Written::Done => {}
                other => return ending_after(other),
            }
        }
        Ok(Ok(Some(Request::Hello { .. }))) => {
            let mismatch = Response::Error {
                code: ErrorCode::ProtocolMismatch,
                message: format!("engine speaks protocol version {PROTOCOL_VERSION}"),
                supported_version: Some(PROTOCOL_VERSION),
            };
            return ending_after(
                write_within(&mut stream, &mismatch, timeouts.frame, &mut stop).await,
            );
        }
        Ok(Ok(Some(_))) => {
            let refusal = error_response(ErrorCode::HandshakeRequired, "send Hello first");
            return ending_after(
                write_within(&mut stream, &refusal, timeouts.frame, &mut stop).await,
            );
        }
        // EOF, malformed first frame, I/O error or timeout: just hang up.
        _ => return Ending::Closed,
    }

    loop {
        let request = tokio::select! {
            r = read_message_within::<_, Request>(&mut stream, timeouts.idle, timeouts.frame) => r,
            _ = stop.changed() => return Ending::Closed,
        };
        let (response, shutdown) = match request {
            Ok(Some(request)) => {
                tokio::select! {
                    answered = dispatch(api.as_ref(), request) => answered,
                    _ = stop.changed() => return Ending::Closed,
                }
            }
            Ok(None) => return Ending::Closed,
            // Framing is intact after a JSON error: report it and carry on.
            Err(IpcError::Malformed(_)) => (
                error_response(ErrorCode::BadRequest, "malformed or unknown request"),
                false,
            ),
            Err(IpcError::Timeout) => {
                tracing::debug!("closing idle or stalled IPC connection");
                return Ending::Closed;
            }
            // Oversize frame or I/O failure: the stream cannot be trusted.
            Err(e) => {
                tracing::debug!(error = %e, "closing IPC connection");
                return Ending::Closed;
            }
        };
        match write_within(&mut stream, &response, timeouts.frame, &mut stop).await {
            Written::Done => {}
            other => return ending_after(other),
        }
        if shutdown {
            tracing::info!("shutdown requested over IPC");
            shutdown_requested.notify_one();
        }
    }
}
