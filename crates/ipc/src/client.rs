use std::os::windows::io::AsRawHandle;
use std::time::Duration;

use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::time::{sleep, timeout};
use twologit_core::query::{
    CategoryRecord, DbInfo, DeviceRecord, Page, SourceRecord, SpanDetail, SpanQuery, SpanRecord,
    SubjectQuery, SubjectRecord, Totals, TotalsQuery,
};
use windows::Win32::Foundation::HANDLE;

use crate::error::{IpcError, Result};
use crate::frame::{read_message, write_message};
use crate::protocol::{EngineStatus, ErrorCode, PROTOCOL_VERSION, Request, Response};
use crate::security::{pipe_name_for_current_user, verify_pipe_server};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const BUSY_RETRIES: u32 = 20;
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(50);
// Win32 error codes surfaced by opening a named pipe.
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PIPE_BUSY: i32 = 231;

/// Client connection to the engine (one request in flight at a time).
pub struct Client {
    pipe: NamedPipeClient,
    engine_version: String,
}

impl Client {
    /// Connect to the current user's engine pipe and perform the handshake.
    pub async fn connect_current_user() -> Result<Self> {
        Self::connect(&pipe_name_for_current_user()?).await
    }

    /// Connect to `pipe_name`, verify that the pipe belongs to the current
    /// user at Medium integrity or above (otherwise
    /// [`IpcError::UntrustedServer`], before anything is sent), then perform
    /// the handshake.
    pub async fn connect(pipe_name: &str) -> Result<Self> {
        let mut pipe = open_pipe(pipe_name).await?;
        verify_pipe_server(HANDLE(pipe.as_raw_handle()))?;

        let hello = Request::Hello {
            protocol_version: PROTOCOL_VERSION,
            client: format!("2logit-client/{}", env!("CARGO_PKG_VERSION")),
        };
        match roundtrip(&mut pipe, &hello).await? {
            Response::Hello {
                protocol_version,
                engine_version,
            } if protocol_version == PROTOCOL_VERSION => Ok(Self {
                pipe,
                engine_version,
            }),
            Response::Hello {
                protocol_version, ..
            } => Err(IpcError::ProtocolMismatch {
                ours: PROTOCOL_VERSION,
                engine: Some(protocol_version),
            }),
            other => Err(unexpected(other)),
        }
    }

    pub fn engine_version(&self) -> &str {
        &self.engine_version
    }

    pub async fn ping(&mut self) -> Result<()> {
        match roundtrip(&mut self.pipe, &Request::Ping).await? {
            Response::Pong => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    pub async fn status(&mut self) -> Result<EngineStatus> {
        match roundtrip(&mut self.pipe, &Request::GetStatus).await? {
            Response::Status(status) => Ok(status),
            other => Err(unexpected(other)),
        }
    }

    /// Ask the engine to shut down. Returns once it has acknowledged.
    pub async fn shutdown(&mut self) -> Result<()> {
        match roundtrip(&mut self.pipe, &Request::Shutdown).await? {
            Response::ShuttingDown => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    // ---- read-only data inspection (protocol 2) ----
    // Engine-side failures arrive as `IpcError::Remote { code, .. }` with
    // `bad_request`, `not_found`, `unavailable`, `response_too_large` or
    // `internal`.

    /// Schema version, file sizes, row counts and device id.
    pub async fn db_info(&mut self) -> Result<DbInfo> {
        match roundtrip(&mut self.pipe, &Request::GetDbInfo).await? {
            Response::DbInfo(info) => Ok(info),
            other => Err(unexpected(other)),
        }
    }

    pub async fn devices(&mut self) -> Result<Vec<DeviceRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListDevices).await? {
            Response::Devices { items } => Ok(items),
            other => Err(unexpected(other)),
        }
    }

    pub async fn sources(&mut self) -> Result<Vec<SourceRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListSources).await? {
            Response::Sources { items } => Ok(items),
            other => Err(unexpected(other)),
        }
    }

    pub async fn categories(&mut self) -> Result<Vec<CategoryRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListCategories).await? {
            Response::Categories { items } => Ok(items),
            other => Err(unexpected(other)),
        }
    }

    pub async fn subjects(&mut self, query: &SubjectQuery) -> Result<Page<SubjectRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListSubjects(query.clone())).await? {
            Response::Subjects(page) => Ok(page),
            other => Err(unexpected(other)),
        }
    }

    pub async fn spans(&mut self, query: &SpanQuery) -> Result<Page<SpanRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListSpans(query.clone())).await? {
            Response::Spans(page) => Ok(page),
            other => Err(unexpected(other)),
        }
    }

    /// One span with corrections, history and tags.
    pub async fn span(&mut self, id: i64) -> Result<SpanDetail> {
        match roundtrip(&mut self.pipe, &Request::GetSpan { id }).await? {
            Response::Span(detail) => Ok(*detail),
            other => Err(unexpected(other)),
        }
    }

    pub async fn totals(&mut self, query: &TotalsQuery) -> Result<Totals> {
        match roundtrip(&mut self.pipe, &Request::GetTotals(query.clone())).await? {
            Response::Totals(totals) => Ok(totals),
            other => Err(unexpected(other)),
        }
    }
}

async fn open_pipe(name: &str) -> Result<NamedPipeClient> {
    let mut attempts = 0;
    loop {
        // Identification level only, set explicitly rather than relying on
        // tokio's default: a rogue server must never be able to impersonate us.
        // 0x0001_0000 == SECURITY_IDENTIFICATION (SecurityIdentification << 16).
        match ClientOptions::new()
            .security_qos_flags(0x0001_0000)
            .open(name)
        {
            Ok(pipe) => return Ok(pipe),
            Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
                return Err(IpcError::EngineNotRunning);
            }
            // All instances busy: the server is between accepts. Retry briefly.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < BUSY_RETRIES => {
                attempts += 1;
                sleep(BUSY_RETRY_DELAY).await;
            }
            Err(e) => return Err(IpcError::Io(e)),
        }
    }
}

async fn roundtrip(pipe: &mut NamedPipeClient, request: &Request) -> Result<Response> {
    let exchange = async {
        write_message(pipe, request).await?;
        read_message::<_, Response>(pipe)
            .await?
            .ok_or_else(|| IpcError::Unexpected("engine closed the connection".into()))
    };
    match timeout(REQUEST_TIMEOUT, exchange).await {
        Ok(Ok(Response::Error {
            code: ErrorCode::ProtocolMismatch,
            supported_version,
            ..
        })) => Err(IpcError::ProtocolMismatch {
            ours: PROTOCOL_VERSION,
            engine: supported_version,
        }),
        Ok(Ok(Response::Error { code, message, .. })) => Err(IpcError::Remote { code, message }),
        Ok(result) => result,
        Err(_) => Err(IpcError::Timeout),
    }
}

fn unexpected(response: Response) -> IpcError {
    let mut text = format!("{response:?}");
    if text.len() > 200 {
        let mut cut = 200;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("...");
    }
    IpcError::Unexpected(text)
}
