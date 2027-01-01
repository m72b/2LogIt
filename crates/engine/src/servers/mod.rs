//! Media servers (Feature 7b, ADR 0006): Jellyfin, Plex and the Stremio
//! addon.
//!
//! One dedicated thread (`2logit-servers`) runs a current-thread tokio
//! runtime with: one connection task per enabled, signed-in server (event
//! driven: the server's WebSocket; reconnects with capped exponential
//! backoff and jitter), the Stremio addon listener while it is on, history
//! syncs, and the IPC requests. While nothing happens every task waits on a
//! socket or a timer (WebSocket keep-alives every 30-45 s while connected,
//! an hourly check for due history syncs).
//!
//! Live sessions go to the media thread ([`MediaControl::remote_sessions`]),
//! which applies Feature 7a's rules (only playing time, 30 s minimum, one
//! span per item across sources). Database work goes through the writer.
//! Tokens are decrypted only for the connection or request that needs them.

// The error variant of the request helpers is the IPC answer itself, built
// once per request; boxing it would only add noise.
#![allow(clippy::result_large_err)]

pub mod items;
pub mod jellyfin;
pub mod net;
pub mod plex;
pub mod secret;
pub mod stremio;
pub mod trakt;
mod trakt_session;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use tokio::sync::{mpsc, oneshot};
use twologit_core::config::StremioConfig;
use twologit_core::query::{
    HistoryAvailability, MediaServerKind, MediaServerRecord, MediaServerTest, PlexPin,
    PlexPinState, PlexPinStatus, ServerConnection, StremioStatus,
};
use twologit_core::secret::SecretString;
use twologit_core::{TzOffsetMin, UtcMillis};
use twologit_ipc::{ErrorCode, MediaServerCommand, QueryFuture, Response};
use twologit_storage::calendar as calendar_store;
use twologit_storage::media_servers::{self as store, HistorySync, ServerRow};
use twologit_storage::{Clock, Error as StorageError, WriterClient};

use crate::media::{MediaControl, RemoteSession};
use net::{BaseUrl, NetError};

/// Live source and name of Stremio playback.
pub const STREMIO_SOURCE: &str = "stremio";
const STREMIO_NAME: &str = "Stremio";
/// Reconnect backoff.
const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(300);
/// Sessions of a server that stays unreachable this long are ended.
const SESSION_GRACE: Duration = Duration::from_secs(60);
/// History syncs: at most this often automatically ...
const HISTORY_EVERY: Duration = Duration::from_secs(12 * 3600);
/// ... and `sync_now` at most once per this interval.
const SYNC_NOW_MIN: Duration = Duration::from_secs(5);
/// A PIN poll contacts plex.tv at most once per this interval.
const PIN_POLL_MIN: Duration = Duration::from_millis(900);

/// What a server says about itself (unauthenticated).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub id: Option<String>,
    pub name: Option<String>,
    pub version: Option<String>,
}

/// Result of reading a server's play history.
pub enum HistoryRead {
    Items {
        items: Vec<twologit_storage::imports::MirrorItem>,
        invalid: u64,
        /// Shown as the history message (e.g. the time-zone fallback).
        note: Option<String>,
    },
    /// No history on this server (`message` says why).
    Unavailable(String),
}

/// How a live connection ended.
#[derive(Debug)]
pub enum ConnEnd {
    Closed,
    /// The token was refused.
    Auth,
    Failed(NetError),
}

/// What a connection needs.
pub struct Live<'a> {
    pub server_id: i64,
    pub base: &'a BaseUrl,
    pub token: &'a SecretString,
    pub user_id: &'a str,
    pub client_id: &'a str,
    pub on_sessions: &'a (dyn Fn(Vec<RemoteSession>) + Send + Sync),
    pub on_connected: &'a (dyn Fn() + Send + Sync),
    /// The server accepted the WebSocket token only in the query form last
    /// time: try that first (saves a refused request on every reconnect).
    pub ws_query_form: &'a AtomicBool,
}

/// The order of WebSocket attempts: header form first, unless the query
/// form was the one that worked last time (`true` = query form).
pub fn ws_order(live: &Live<'_>) -> [bool; 2] {
    if live.ws_query_form.load(Ordering::Relaxed) {
        [true, false]
    } else {
        [false, true]
    }
}

/// After one attempt: whether to try the other form (only after a refusal
/// on the first attempt). Remembers the form that worked.
pub fn ws_try_other<T>(
    result: &Result<T, NetError>,
    attempt: usize,
    query: bool,
    live: &Live<'_>,
) -> bool {
    match result {
        Ok(_) => {
            live.ws_query_form.store(query, Ordering::Relaxed);
            false
        }
        Err(NetError::Status(401 | 403)) => attempt == 0,
        Err(_) => false,
    }
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Endpoints and start-up settings.
#[derive(Debug, Clone)]
pub struct ServersConfig {
    /// `https://plex.tv` (tests: a local fake).
    pub plex_tv: String,
    /// Start of the browser page that confirms a Plex PIN.
    pub plex_app_auth: String,
    /// `https://v3-cinemeta.strem.io` (tests: a local fake).
    pub cinemeta: String,
    pub stremio: StremioConfig,
}

impl Default for ServersConfig {
    fn default() -> Self {
        Self {
            plex_tv: "https://plex.tv".into(),
            plex_app_auth: "https://app.plex.tv/auth#?".into(),
            cinemeta: "https://v3-cinemeta.strem.io".into(),
            stremio: StremioConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct LiveState {
    connection: ServerConnection,
    last_error: Option<String>,
    playing_now: u32,
    syncing: bool,
    last_sync_now: Option<Instant>,
    last_auto_sync: Option<Instant>,
}

struct PinEntry {
    server_id: i64,
    pin: plex::Pin,
    expires_ms: UtcMillis,
    last_poll: Option<Instant>,
}

#[derive(Default)]
struct State {
    live: Mutex<HashMap<i64, LiveState>>,
    pins: Mutex<HashMap<i64, PinEntry>>,
    stremio: Mutex<StremioStatus>,
    stremio_accepted: AtomicU64,
    stremio_rejected: AtomicU64,
}

impl State {
    fn update(&self, id: i64, f: impl FnOnce(&mut LiveState)) {
        f(self
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id)
            .or_default());
    }

    fn get(&self, id: i64) -> LiveState {
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
            .unwrap_or_default()
    }
}

impl stremio::Counters for State {
    fn accepted(&self) {
        self.stremio_accepted.fetch_add(1, Ordering::Relaxed);
        let mut s = self.stremio.lock().unwrap_or_else(PoisonError::into_inner);
        s.events_received = self.stremio_accepted.load(Ordering::Relaxed);
        s.last_event_utc_ms = Some(twologit_storage::clock::system_now_ms());
    }

    fn rejected(&self) {
        self.stremio_rejected.fetch_add(1, Ordering::Relaxed);
        self.stremio
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .events_rejected = self.stremio_rejected.load(Ordering::Relaxed);
    }

    fn manifest_read(&self) {
        self.stremio
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .manifest_read_utc_ms = Some(twologit_storage::clock::system_now_ms());
    }
}

enum Msg {
    Request(MediaServerCommand, oneshot::Sender<Response>),
    Restart(i64),
    StopConn(i64),
    SyncIfDue(i64),
    Resume,
    Stremio(StremioConfig),
    Stop,
}

struct Ctx {
    writer: WriterClient,
    media: Option<MediaControl>,
    clock: Arc<dyn Clock>,
    client_id: String,
    plex_tv: Result<BaseUrl, NetError>,
    plex_app_auth: String,
    cinemeta: Result<BaseUrl, NetError>,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
    state: Arc<State>,
    tx: mpsc::UnboundedSender<Msg>,
    trakt: trakt_session::Control,
}

impl Ctx {
    fn now(&self) -> UtcMillis {
        self.clock.now_ms()
    }

    fn send_sessions(
        &self,
        source: &str,
        name: &str,
        detection: &'static str,
        list: Vec<RemoteSession>,
    ) {
        if let Some(media) = &self.media {
            media.remote_sessions(source, name, detection, list);
        }
    }

    fn clear_sessions(&self, kind: MediaServerKind, id: i64) {
        self.state.update(id, |s| s.playing_now = 0);
        self.send_sessions(
            &store::live_source_id(kind, id),
            "",
            kind.as_str(),
            Vec::new(),
        );
    }
}

/// Run a job on the writer connection and wait for it.
async fn db<R: Send + 'static>(
    writer: &WriterClient,
    f: impl FnOnce(&mut Connection) -> twologit_storage::Result<R> + Send + 'static,
) -> Result<R, StorageError> {
    let (tx, rx) = oneshot::channel();
    writer.exec(move |conn| {
        let _ = tx.send(f(conn));
    })?;
    rx.await.map_err(|_| StorageError::WriterStopped)?
}

/// Cheap, cloneable handle to the media server service.
#[derive(Clone)]
pub struct ServersControl {
    tx: mpsc::UnboundedSender<Msg>,
    state: Arc<State>,
}

impl ServersControl {
    /// Answer a media-server request.
    pub fn request(&self, command: MediaServerCommand) -> QueryFuture {
        let (tx, rx) = oneshot::channel();
        let queued = self.tx.send(Msg::Request(command, tx)).is_ok();
        Box::pin(async move {
            if !queued {
                return unavailable("media servers are not running");
            }
            match tokio::time::timeout(Duration::from_secs(33), rx).await {
                Ok(Ok(r)) => r,
                _ => unavailable("the request did not finish in time"),
            }
        })
    }

    /// Back from sleep: reconnect everything at once.
    pub fn resume(&self) {
        let _ = self.tx.send(Msg::Resume);
    }

    /// New Stremio settings (already written to the config).
    pub fn set_stremio(&self, config: StremioConfig) {
        let _ = self.tx.send(Msg::Stremio(config));
    }

    pub fn stremio_status(&self) -> StremioStatus {
        self.state
            .stremio
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The running service (stopped with the providers, before the writer).
pub struct Servers {
    control: ServersControl,
    thread: Option<JoinHandle<()>>,
}

impl Servers {
    pub fn start(
        config: ServersConfig,
        writer: WriterClient,
        media: Option<MediaControl>,
        clock: Arc<dyn Clock>,
        client_id: String,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let state = Arc::new(State::default());
        let ctx = Arc::new(Ctx {
            writer,
            media,
            clock,
            client_id,
            plex_tv: BaseUrl::parse(&config.plex_tv),
            plex_app_auth: config.plex_app_auth.clone(),
            cinemeta: BaseUrl::parse(&config.cinemeta),
            tz_at: crate::clock::tz_offset_at,
            state: state.clone(),
            tx: tx.clone(),
            trakt: trakt_session::Control::default(),
        });
        let stremio = config.stremio;
        let thread = std::thread::Builder::new()
            .name("2logit-servers".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::error!(error = %e, "media servers: no runtime");
                        return;
                    }
                };
                runtime.block_on(main_loop(ctx, rx, stremio));
                runtime.shutdown_timeout(Duration::from_millis(500));
            })?;
        Ok(Self {
            control: ServersControl { tx, state },
            thread: Some(thread),
        })
    }

    pub fn control(&self) -> ServersControl {
        self.control.clone()
    }

    /// Stop every connection and the listener. Open spans stay open (the
    /// writer ends them with `shutdown`).
    pub fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = self.control.tx.send(Msg::Stop);
            if thread.join().is_err() {
                tracing::error!("the media server thread panicked");
            }
        }
    }
}

impl Drop for Servers {
    fn drop(&mut self) {
        self.stop();
    }
}

fn unavailable(message: &str) -> Response {
    Response::error(ErrorCode::Unavailable, message)
}

fn storage_error(e: StorageError) -> Response {
    match e {
        StorageError::NotFound(m) => Response::error(ErrorCode::NotFound, m),
        StorageError::Invalid(v) => Response::error(ErrorCode::BadRequest, v.to_string()),
        StorageError::Conflict(m) => Response::error(ErrorCode::Conflict, m),
        StorageError::WriterStopped => unavailable("the engine is stopping"),
        other => {
            tracing::error!(error = %other, "media server request failed");
            Response::error(
                ErrorCode::Internal,
                "the request failed; see the engine log",
            )
        }
    }
}

fn net_error(e: &NetError) -> Response {
    match e {
        NetError::Policy(_) | NetError::Status(400 | 401 | 403) => {
            Response::error(ErrorCode::BadRequest, e.to_string())
        }
        _ => Response::error(ErrorCode::Unavailable, e.to_string()),
    }
}

// ---------------------------------------------------------------- main loop

struct StremioTasks {
    listener: tokio::task::JoinHandle<()>,
    player: tokio::task::JoinHandle<()>,
    /// Keeps the calendar's shows and dates (while `calendar` is on).
    calendar: Option<tokio::task::JoinHandle<()>>,
    /// Makes the player task send its current state again (after a resume:
    /// the media tracker drops server sessions when the PC sleeps).
    resend: Arc<tokio::sync::Notify>,
}

async fn main_loop(ctx: Arc<Ctx>, mut rx: mpsc::UnboundedReceiver<Msg>, stremio: StremioConfig) {
    let mut conns: HashMap<i64, (MediaServerKind, tokio::task::JoinHandle<()>)> = HashMap::new();
    match db(&ctx.writer, |c| store::list_servers(c)).await {
        Ok(rows) => {
            for row in rows {
                initial_state(&ctx, &row);
                if row.enabled && row.has_secret {
                    let task = tokio::spawn(run_connection(ctx.clone(), row.id));
                    conns.insert(row.id, (row.kind, task));
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "could not read the media servers"),
    }
    let mut stremio_tasks = start_stremio(&ctx, stremio).await;
    let mut tick = tokio::time::interval(Duration::from_secs(3600));
    tick.tick().await;
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                None | Some(Msg::Stop) => break,
                Some(Msg::Request(command, reply)) => {
                    let ctx = ctx.clone();
                    tokio::spawn(async move {
                        let _ = reply.send(handle(&ctx, command).await);
                    });
                }
                Some(Msg::Restart(id)) => {
                    if let Some((kind, task)) = conns.remove(&id) {
                        task.abort();
                        ctx.clear_sessions(kind, id);
                    }
                    if let Ok(Some(row)) = db(&ctx.writer, move |c| store::get_server(c, id)).await {
                        let task = tokio::spawn(run_connection(ctx.clone(), id));
                        conns.insert(id, (row.kind, task));
                    }
                }
                Some(Msg::StopConn(id)) => {
                    if let Some((kind, task)) = conns.remove(&id) {
                        task.abort();
                        ctx.clear_sessions(kind, id);
                    }
                    ctx.state.update(id, |s| {
                        s.connection = ServerConnection::Off;
                        s.playing_now = 0;
                    });
                }
                Some(Msg::SyncIfDue(id)) => {
                    let due = ctx
                        .state
                        .get(id)
                        .last_auto_sync
                        .is_none_or(|t| t.elapsed() >= HISTORY_EVERY);
                    if due {
                        ctx.state.update(id, |s| s.last_auto_sync = Some(Instant::now()));
                        tokio::spawn(sync_history(ctx.clone(), id, false, None));
                    }
                }
                Some(Msg::Resume) => {
                    if let Some(t) = &stremio_tasks {
                        t.resend.notify_one();
                    }
                    let ids: Vec<i64> = conns.keys().copied().collect();
                    for id in ids {
                        let _ = ctx.tx.send(Msg::Restart(id));
                    }
                }
                Some(Msg::Stremio(config)) => {
                    if let Some(t) = stremio_tasks.take() {
                        t.listener.abort();
                        t.player.abort();
                        if let Some(c) = &t.calendar {
                            c.abort();
                        }
                        // Wait until the listener is closed, so its port can be bound again.
                        let _ = t.listener.await;
                        let _ = t.player.await;
                        if let Some(c) = t.calendar {
                            let _ = c.await;
                        }
                        ctx.send_sessions(STREMIO_SOURCE, STREMIO_NAME, "stremio", Vec::new());
                    }
                    stremio_tasks = start_stremio(&ctx, config).await;
                }
            },
            _ = tick.tick() => {
                let ids: Vec<i64> = conns.keys().copied().collect();
                for id in ids {
                    if ctx.state.get(id).connection == ServerConnection::Connected {
                        let _ = ctx.tx.send(Msg::SyncIfDue(id));
                    }
                }
            }
        }
    }
    for (_, (_, task)) in conns {
        task.abort();
    }
    if let Some(t) = stremio_tasks {
        t.listener.abort();
        t.player.abort();
        if let Some(c) = t.calendar {
            c.abort();
        }
    }
    ctx.trakt.finish_refresh().await;
}

fn initial_state(ctx: &Ctx, row: &ServerRow) {
    ctx.state.update(row.id, |s| {
        s.connection = if !row.enabled {
            ServerConnection::Off
        } else if row.status == "auth_failed" {
            ServerConnection::AuthFailed
        } else if row.has_secret {
            ServerConnection::Connecting
        } else {
            ServerConnection::SignedOut
        };
    });
}

/// A delay between 80 % and 120 % of `d`.
fn jitter(d: Duration) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |t| t.subsec_nanos());
    let factor = 0.8 + f64::from(nanos % 1000) / 2500.0;
    d.mul_f64(factor)
}

/// After a refused token: wait this long before trying it again ...
const AUTH_RETRY: Duration = Duration::from_secs(300);
/// ... and forget it only when it is refused again at least this long after
/// the first refusal.
const AUTH_FORGET_AFTER: Duration = Duration::from_secs(300);

/// Record a refusal; `true` = forget the token now.
fn auth_refused(first: &mut Option<Instant>, now: Instant) -> bool {
    match *first {
        Some(at) if now.saturating_duration_since(at) >= AUTH_FORGET_AFTER => true,
        Some(_) => false,
        None => {
            *first = Some(now);
            false
        }
    }
}

/// Keep one server connected until its task is aborted, it is switched off
/// or its token is refused.
async fn run_connection(ctx: Arc<Ctx>, id: i64) {
    let mut backoff = BACKOFF_MIN;
    let mut down_since: Option<Instant> = None;
    let mut first_refusal: Option<Instant> = None;
    let ws_query_form = AtomicBool::new(false);
    loop {
        let loaded = db(&ctx.writer, move |c| {
            Ok((store::get_server(c, id)?, store::load_secret(c, id)?))
        })
        .await;
        let (row, blob) = match loaded {
            Ok((Some(row), blob)) => (row, blob),
            Ok((None, _)) | Err(StorageError::WriterStopped) => return,
            Err(e) => {
                tracing::warn!(error = %e, "could not load a media server");
                tokio::time::sleep(jitter(backoff)).await;
                continue;
            }
        };
        initial_state(&ctx, &row);
        let (Some(blob), true) = (blob, row.enabled) else {
            ctx.clear_sessions(row.kind, id);
            return;
        };
        let fail = |message: String| {
            ctx.state.update(id, |s| {
                s.connection = ServerConnection::Error;
                s.last_error = Some(message);
            });
        };
        let token = match secret::unprotect(&blob) {
            Ok(t) => t,
            Err(m) => {
                fail(m);
                return;
            }
        };
        let base = match BaseUrl::parse(&row.base_url) {
            Ok(b) => b,
            Err(e) => {
                fail(e.to_string());
                return;
            }
        };
        let Some(user_id) = row.user_id.clone() else {
            fail("no account; sign in again".into());
            return;
        };
        let source = store::live_source_id(row.kind, id);
        let name = row.display_name.clone();
        let detection = row.kind.as_str();
        let sink_ctx = ctx.clone();
        let on_sessions = move |list: Vec<RemoteSession>| {
            let playing = list.iter().filter(|s| s.playing).count() as u32;
            sink_ctx.state.update(id, |s| s.playing_now = playing);
            sink_ctx.send_sessions(&source, &name, detection, list);
        };
        let conn_ctx = ctx.clone();
        let was_refused = row.status == "auth_failed";
        let on_connected = move || {
            if was_refused {
                let now = conn_ctx.now();
                let writer = conn_ctx.writer.clone();
                tokio::spawn(async move {
                    let _ = db(&writer, move |c| store::mark_signed_in(c, id, now)).await;
                });
            }
            conn_ctx.state.update(id, |s| {
                s.connection = ServerConnection::Connected;
                s.last_error = None;
            });
            let _ = conn_ctx.tx.send(Msg::SyncIfDue(id));
        };
        let live = Live {
            server_id: id,
            base: &base,
            token: &token,
            user_id: &user_id,
            client_id: &ctx.client_id,
            on_sessions: &on_sessions,
            on_connected: &on_connected,
            ws_query_form: &ws_query_form,
        };
        let started = Instant::now();
        let end = match row.kind {
            MediaServerKind::Jellyfin => jellyfin::connect_once(&live).await,
            MediaServerKind::Plex => plex::connect_once(&live).await,
        };
        drop(token);
        match end {
            ConnEnd::Auth => {
                // A one-off 401/403 (a reverse proxy, a restarting server)
                // must not cost the user their sign-in: the token is kept
                // and retried; only a second refusal at least
                // AUTH_FORGET_AFTER after the first deletes it.
                let now = ctx.now();
                let forget = auth_refused(&mut first_refusal, Instant::now());
                tracing::warn!(
                    server_id = id,
                    forget,
                    "a media server refused the access token"
                );
                let _ = db(&ctx.writer, move |c| {
                    if forget {
                        store::set_auth_failed(c, id, now)
                    } else {
                        store::mark_auth_failed(c, id, now)
                    }
                })
                .await;
                ctx.state.update(id, |s| {
                    s.connection = ServerConnection::AuthFailed;
                    s.last_error = Some(if forget {
                        "the server keeps refusing the access token; sign in again".into()
                    } else {
                        "the server refused the access token; retrying in a few minutes".into()
                    });
                });
                ctx.clear_sessions(row.kind, id);
                if forget {
                    return;
                }
                tokio::time::sleep(jitter(AUTH_RETRY)).await;
                continue;
            }
            ConnEnd::Closed => {
                ctx.state
                    .update(id, |s| s.connection = ServerConnection::Connecting);
            }
            ConnEnd::Failed(e) => {
                tracing::info!(server_id = id, error = %e, "media server connection ended");
                fail(e.to_string());
            }
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = BACKOFF_MIN;
            down_since = None;
            first_refusal = None;
        }
        let since = *down_since.get_or_insert_with(Instant::now);
        tokio::time::sleep(jitter(backoff)).await;
        if since.elapsed() >= SESSION_GRACE {
            ctx.clear_sessions(row.kind, id);
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

// ---------------------------------------------------------------- history

/// Clears `syncing` however the sync ends (also on a panic).
struct SyncingGuard<'a> {
    state: &'a State,
    id: i64,
}

impl Drop for SyncingGuard<'_> {
    fn drop(&mut self) {
        self.state.update(self.id, |s| s.syncing = false);
    }
}

async fn sync_history(ctx: Arc<Ctx>, id: i64, accept: bool, done: Option<oneshot::Sender<()>>) {
    let already = {
        let mut live = ctx
            .state
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let s = live.entry(id).or_default();
        std::mem::replace(&mut s.syncing, true)
    };
    if !already {
        let _guard = SyncingGuard {
            state: &ctx.state,
            id,
        };
        sync_history_inner(&ctx, id, accept).await;
    }
    if let Some(done) = done {
        let _ = done.send(());
    }
}

async fn sync_history_inner(ctx: &Arc<Ctx>, id: i64, accept: bool) {
    let Ok((Some(row), Some(blob))) = db(&ctx.writer, move |c| {
        Ok((store::get_server(c, id)?, store::load_secret(c, id)?))
    })
    .await
    else {
        return;
    };
    let (Ok(token), Ok(base), Some(user_id)) = (
        secret::unprotect(&blob),
        BaseUrl::parse(&row.base_url),
        row.user_id.clone(),
    ) else {
        return;
    };
    let kind = row.kind;
    let identity = match kind {
        MediaServerKind::Jellyfin => jellyfin::test(&base).await,
        MediaServerKind::Plex => plex::test(&base, &ctx.client_id).await,
    };
    let fingerprint = identity.ok().and_then(|i| i.id);
    let noop_sessions = |_: Vec<RemoteSession>| {};
    let noop = || {};
    let no_ws = AtomicBool::new(false);
    let live = Live {
        server_id: id,
        base: &base,
        token: &token,
        user_id: &user_id,
        client_id: &ctx.client_id,
        on_sessions: &noop_sessions,
        on_connected: &noop,
        ws_query_form: &no_ws,
    };
    let now = ctx.now();
    let tz_at = ctx.tz_at;
    let read = match kind {
        MediaServerKind::Jellyfin => jellyfin::read_history(&live, tz_at, now).await,
        MediaServerKind::Plex => plex::read_history(&live, tz_at, now).await,
    };
    drop(token);
    let result = match read {
        Ok(HistoryRead::Unavailable(message)) => {
            db(&ctx.writer, move |c| {
                store::set_history(c, id, HistoryAvailability::Unavailable, Some(&message), now)
            })
            .await
        }
        Ok(HistoryRead::Items {
            items,
            invalid,
            note,
        }) => {
            let req = HistorySync {
                kind,
                server_id: id,
                display_name: row.display_name.clone(),
                items,
                fingerprint: fingerprint.clone(),
                invalid,
                accept,
            };
            db(&ctx.writer, move |c| {
                store::set_history(c, id, HistoryAvailability::Available, note.as_deref(), now)?;
                if let Some(f) = &req.fingerprint {
                    store::set_identity(c, id, f, now)?;
                }
                let outcome = store::apply_history_sync(c, &req, now)?;
                tracing::info!(
                    server_id = id,
                    inserted = outcome.counts.last_inserted,
                    hidden = outcome.counts.last_hidden,
                    skipped_live = outcome.counts.last_skipped_live,
                    guarded = outcome.guarded.is_some(),
                    "media server history synced"
                );
                Ok(())
            })
            .await
        }
        Err(e) => {
            let message = e.to_string();
            db(&ctx.writer, move |c| {
                store::record_history_failure(c, kind, id, &message, now).map(|_| ())
            })
            .await
        }
    };
    if let Err(e) = result {
        tracing::warn!(error = %e, "could not store a media server's history");
    }
}

// ---------------------------------------------------------------- records

async fn record(ctx: &Ctx, id: i64) -> Result<MediaServerRecord, StorageError> {
    let (row, state) = db(&ctx.writer, move |c| {
        let row = store::get_server(c, id)?
            .ok_or_else(|| StorageError::NotFound(format!("media server {id}")))?;
        let state = store::history_state(c, row.kind, id)?;
        Ok((row, state))
    })
    .await?;
    Ok(to_record(&row, state.as_ref(), &ctx.state.get(id)))
}

fn to_record(
    row: &ServerRow,
    sync: Option<&twologit_storage::games::SyncState>,
    live: &LiveState,
) -> MediaServerRecord {
    let connection = if !row.enabled {
        ServerConnection::Off
    } else if !row.has_secret {
        if row.status == "auth_failed" {
            ServerConnection::AuthFailed
        } else {
            ServerConnection::SignedOut
        }
    } else {
        live.connection
    };
    MediaServerRecord {
        id: row.id,
        kind: row.kind,
        display_name: row.display_name.clone(),
        base_url: row.base_url.clone(),
        user_name: row.user_name.clone(),
        signed_in: row.has_secret,
        enabled: row.enabled,
        connection,
        last_error: live.last_error.clone(),
        playing_now: live.playing_now,
        live_source_id: store::live_source_id(row.kind, row.id),
        history_source_id: store::history_source_id(row.kind, row.id),
        history: row.history,
        history_message: row.history_message.clone(),
        sync_status: sync.map_or_else(|| "never".to_owned(), |s| s.status.clone()),
        syncing: live.syncing,
        last_sync_attempt_utc_ms: sync.and_then(|s| s.last_attempt_utc_ms),
        last_sync_success_utc_ms: sync.and_then(|s| s.last_success_utc_ms),
        last_sync_error: sync.and_then(|s| s.last_error.clone()),
        pending_guard_warning: sync.and_then(|s| s.guard_warning.clone()),
        counts: sync.map(store::counts_from_state).unwrap_or_default(),
    }
}

async fn record_response(ctx: &Ctx, id: i64) -> Response {
    match record(ctx, id).await {
        Ok(r) => Response::MediaServer(Box::new(r)),
        Err(e) => storage_error(e),
    }
}

async fn list_response(ctx: &Ctx) -> Response {
    let rows = db(&ctx.writer, |c| {
        let rows = store::list_servers(c)?;
        rows.into_iter()
            .map(|r| {
                let s = store::history_state(c, r.kind, r.id)?;
                Ok((r, s))
            })
            .collect::<twologit_storage::Result<Vec<_>>>()
    })
    .await;
    match rows {
        Ok(rows) => Response::MediaServers {
            items: rows
                .iter()
                .map(|(r, s)| to_record(r, s.as_ref(), &ctx.state.get(r.id)))
                .collect(),
        },
        Err(e) => storage_error(e),
    }
}

async fn server(ctx: &Ctx, id: i64) -> Result<ServerRow, Response> {
    match db(&ctx.writer, move |c| store::get_server(c, id)).await {
        Ok(Some(row)) => Ok(row),
        Ok(None) => Err(Response::error(
            ErrorCode::NotFound,
            format!("media server {id} does not exist"),
        )),
        Err(e) => Err(storage_error(e)),
    }
}

fn kind_must_be(row: &ServerRow, kind: MediaServerKind) -> Result<(), Response> {
    if row.kind == kind {
        Ok(())
    } else {
        Err(Response::error(
            ErrorCode::BadRequest,
            format!("media server {} is not a {} server", row.id, kind.as_str()),
        ))
    }
}

/// Encrypt and store a fresh token, then (re)connect and sync.
async fn store_sign_in(
    ctx: &Ctx,
    id: i64,
    token: SecretString,
    user_id: String,
    user_name: String,
    identity: Option<String>,
) -> Response {
    let blob = match secret::protect(&token) {
        Ok(b) => b,
        Err(e) => return Response::error(ErrorCode::Internal, e),
    };
    drop(token);
    let now = ctx.now();
    let stored = db(&ctx.writer, move |c| {
        let row = store::set_signed_in(c, id, &user_id, &user_name, &blob, now)?;
        if let Some(i) = &identity {
            store::set_identity(c, id, i, now)?;
        }
        Ok(row)
    })
    .await;
    if let Err(e) = stored {
        return storage_error(e);
    }
    tracing::info!(server_id = id, "signed in to a media server");
    ctx.state.update(id, |s| {
        s.connection = ServerConnection::Connecting;
        s.last_error = None;
        s.last_auto_sync = None;
    });
    let _ = ctx.tx.send(Msg::Restart(id));
    record_response(ctx, id).await
}

async fn handle(ctx: &Arc<Ctx>, command: MediaServerCommand) -> Response {
    match handle_inner(ctx, command).await {
        Ok(r) | Err(r) => r,
    }
}

async fn handle_inner(ctx: &Arc<Ctx>, command: MediaServerCommand) -> Result<Response, Response> {
    use MediaServerCommand as C;
    Ok(match command {
        C::List => list_response(ctx).await,
        C::Add {
            kind,
            base_url,
            display_name,
        } => {
            let base = BaseUrl::parse(&base_url).map_err(|e| net_error(&e))?;
            let name = display_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| match kind {
                    MediaServerKind::Jellyfin => "Jellyfin".into(),
                    MediaServerKind::Plex => "Plex".into(),
                });
            let url = base.as_string();
            let now = ctx.now();
            let id = db(&ctx.writer, move |c| {
                store::add_server(c, kind, &name, &url, now)
            })
            .await
            .map_err(storage_error)?;
            ctx.state
                .update(id, |s| s.connection = ServerConnection::SignedOut);
            record_response(ctx, id).await
        }
        C::Remove { server_id } => {
            server(ctx, server_id).await?;
            let _ = ctx.tx.send(Msg::StopConn(server_id));
            db(&ctx.writer, move |c| store::remove_server(c, server_id))
                .await
                .map_err(storage_error)?;
            ctx.state
                .live
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&server_id);
            list_response(ctx).await
        }
        C::SetEnabled { server_id, enabled } => {
            let now = ctx.now();
            db(&ctx.writer, move |c| {
                store::set_enabled(c, server_id, enabled, now)
            })
            .await
            .map_err(storage_error)?;
            let _ = ctx.tx.send(if enabled {
                Msg::Restart(server_id)
            } else {
                Msg::StopConn(server_id)
            });
            if enabled {
                ctx.state
                    .update(server_id, |s| s.connection = ServerConnection::Connecting);
            }
            record_response(ctx, server_id).await
        }
        C::Test { server_id } => {
            let row = server(ctx, server_id).await?;
            let base = BaseUrl::parse(&row.base_url).map_err(|e| net_error(&e))?;
            let identity = match row.kind {
                MediaServerKind::Jellyfin => jellyfin::test(&base).await,
                MediaServerKind::Plex => plex::test(&base, &ctx.client_id).await,
            };
            Response::MediaServerTest(match identity {
                Ok(i) => MediaServerTest {
                    reachable: true,
                    server_name: i.name,
                    version: i.version,
                    tls: base.tls,
                    error: None,
                },
                Err(e) => MediaServerTest {
                    reachable: false,
                    tls: base.tls,
                    error: Some(e.to_string()),
                    ..MediaServerTest::default()
                },
            })
        }
        C::JellyfinSignIn {
            server_id,
            username,
            password,
        } => {
            let row = server(ctx, server_id).await?;
            kind_must_be(&row, MediaServerKind::Jellyfin)?;
            let username = username.trim().to_owned();
            if username.is_empty()
                || username.chars().count() > 128
                || username.chars().any(char::is_control)
            {
                return Err(Response::error(
                    ErrorCode::BadRequest,
                    "enter the Jellyfin user name",
                ));
            }
            let base = BaseUrl::parse(&row.base_url).map_err(|e| net_error(&e))?;
            let signed =
                jellyfin::sign_in(&base, &ctx.client_id, server_id, &username, &password).await;
            drop(password);
            let signed = signed.map_err(|e| match e {
                NetError::Status(401 | 403) => Response::error(
                    ErrorCode::BadRequest,
                    "Jellyfin did not accept this user name and password",
                ),
                e => net_error(&e),
            })?;
            store_sign_in(
                ctx,
                server_id,
                signed.token,
                signed.user_id,
                signed.user_name,
                signed.server.id,
            )
            .await
        }
        C::PlexPinStart { server_id } => {
            let row = server(ctx, server_id).await?;
            kind_must_be(&row, MediaServerKind::Plex)?;
            let plex_tv = ctx.plex_tv.as_ref().map_err(net_error)?;
            let pin = plex::create_pin(plex_tv, &ctx.client_id)
                .await
                .map_err(|e| net_error(&e))?;
            let expires_ms = ctx.now() + pin.expires_in_s * 1000;
            let answer = PlexPin {
                server_id,
                pin_id: pin.id,
                code: pin.code.clone(),
                auth_url: plex::auth_url(&ctx.plex_app_auth, &ctx.client_id, &pin.code),
                expires_utc_ms: expires_ms,
            };
            let mut pins = ctx
                .state
                .pins
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let now = ctx.now();
            pins.retain(|_, p| p.expires_ms > now);
            pins.insert(
                pin.id,
                PinEntry {
                    server_id,
                    pin,
                    expires_ms,
                    last_poll: None,
                },
            );
            Response::PlexPin(answer)
        }
        C::PlexPinPoll { server_id, pin_id } => {
            let status = |state: PlexPinState, message: Option<String>| {
                Response::PlexPinStatus(Box::new(PlexPinStatus {
                    state,
                    message,
                    server: None,
                }))
            };
            let now = ctx.now();
            let pin = {
                let mut pins = ctx
                    .state
                    .pins
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                match pins.get_mut(&pin_id) {
                    Some(p) if p.server_id == server_id && p.expires_ms > now => {
                        if p.last_poll.is_some_and(|t| t.elapsed() < PIN_POLL_MIN) {
                            return Ok(status(PlexPinState::Waiting, None));
                        }
                        p.last_poll = Some(Instant::now());
                        p.pin.clone()
                    }
                    Some(_) | None => {
                        pins.remove(&pin_id);
                        return Ok(status(
                            PlexPinState::Expired,
                            Some("the sign-in expired; start again".into()),
                        ));
                    }
                }
            };
            let plex_tv = ctx.plex_tv.as_ref().map_err(net_error)?;
            let token = match plex::check_pin(plex_tv, &ctx.client_id, &pin).await {
                Ok(Some(t)) => t,
                Ok(None) => return Ok(status(PlexPinState::Waiting, None)),
                Err(NetError::Status(404)) => {
                    ctx.state
                        .pins
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&pin_id);
                    return Ok(status(
                        PlexPinState::Expired,
                        Some("the PIN expired".into()),
                    ));
                }
                Err(e) => return Ok(status(PlexPinState::Failed, Some(e.to_string()))),
            };
            ctx.state
                .pins
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&pin_id);
            match plex_sign_in(ctx, server_id, token).await {
                Response::MediaServer(record) => Response::PlexPinStatus(Box::new(PlexPinStatus {
                    state: PlexPinState::Granted,
                    message: None,
                    server: Some(*record),
                })),
                Response::Error { message, .. } => status(PlexPinState::Failed, Some(message)),
                other => other,
            }
        }
        C::PlexSetToken { server_id, token } => {
            let row = server(ctx, server_id).await?;
            kind_must_be(&row, MediaServerKind::Plex)?;
            if !plex::check_token(token.expose()) {
                return Err(Response::error(
                    ErrorCode::BadRequest,
                    "this does not look like a Plex token",
                ));
            }
            plex_sign_in(ctx, server_id, token).await
        }
        C::SyncNow { server_id } | C::AcceptChanges { server_id } => {
            let accept = matches!(command, C::AcceptChanges { .. });
            let row = server(ctx, server_id).await?;
            if !row.has_secret {
                return Err(Response::error(ErrorCode::Conflict, "sign in first"));
            }
            let live = ctx.state.get(server_id);
            let throttled = !accept
                && live
                    .last_sync_now
                    .is_some_and(|t| t.elapsed() < SYNC_NOW_MIN);
            if !throttled && !live.syncing {
                ctx.state
                    .update(server_id, |s| s.last_sync_now = Some(Instant::now()));
                let (tx, rx) = oneshot::channel();
                tokio::spawn(sync_history(ctx.clone(), server_id, accept, Some(tx)));
                let _ = tokio::time::timeout(Duration::from_secs(3), rx).await;
            }
            record_response(ctx, server_id).await
        }
        C::Status { server_id } => record_response(ctx, server_id).await,
        C::TraktStatus => trakt_session::status(ctx).await?,
        C::TraktSignInStart { client_id } => trakt_session::start(ctx, client_id).await?,
        C::TraktSignInPoll { sign_in_id } => trakt_session::poll(ctx, sign_in_id),
        C::TraktSyncNow => trakt_session::sync(ctx).await?,
        C::TraktDisconnect => trakt_session::disconnect(ctx).await?,
        C::StremioStatus => Response::StremioStatus(
            ctx.state
                .stremio
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        ),
    })
}

async fn plex_sign_in(ctx: &Ctx, id: i64, token: SecretString) -> Response {
    let Ok(plex_tv) = ctx.plex_tv.as_ref() else {
        return unavailable("plex.tv address is not valid");
    };
    let (user_id, user_name) = match plex::account(plex_tv, &ctx.client_id, &token).await {
        Ok(a) => a,
        Err(NetError::Status(401 | 403)) => {
            return Response::error(ErrorCode::BadRequest, "plex.tv did not accept this token");
        }
        Err(e) => return net_error(&e),
    };
    // Only the server owner can be tracked (only the owner may read the
    // sessions): check before storing anything. The server's identity is
    // read later by the history sync (keeps a PIN poll within its timeout).
    let base = match server(ctx, id).await {
        Ok(row) => match BaseUrl::parse(&row.base_url) {
            Ok(base) => base,
            Err(e) => return net_error(&e),
        },
        Err(r) => return r,
    };
    match plex::owner_check(&base, &ctx.client_id, &token).await {
        Ok(()) => {}
        Err(NetError::Status(401 | 403)) => {
            return Response::error(
                ErrorCode::BadRequest,
                "Only the server owner's account can be tracked: this Plex account may not \
                 read the server's sessions",
            );
        }
        Err(e) => return net_error(&e),
    }
    store_sign_in(ctx, id, token, user_id, user_name, None).await
}

// ---------------------------------------------------------------- Stremio

async fn start_stremio(ctx: &Arc<Ctx>, config: StremioConfig) -> Option<StremioTasks> {
    let set = |f: &dyn Fn(&mut StremioStatus)| {
        f(&mut ctx
            .state
            .stremio
            .lock()
            .unwrap_or_else(PoisonError::into_inner));
    };
    set(&|s| {
        s.enabled = config.enabled;
        s.cinemeta = config.cinemeta;
        s.calendar = config.calendar;
        s.listening = false;
        s.error = None;
        s.addon_url = config
            .enabled
            .then(|| format!("http://127.0.0.1:{}/manifest.json", config.port));
    });
    // Next episodes off: nothing of the calendar is kept (also when the
    // config file was changed by hand).
    let kept = if config.calendar {
        db(&ctx.writer, |c| {
            Ok((calendar_store::show_count(c)?, calendar_store::received(c)?))
        })
        .await
    } else {
        db(&ctx.writer, |c| {
            calendar_store::clear(c).map(|()| (0, None))
        })
        .await
    };
    match kept {
        Ok((shows, received)) => set(&|s| {
            s.calendar_shows = shows;
            s.calendar_received_utc_ms = received;
        }),
        Err(e) => tracing::warn!(error = %e, "could not read the Stremio calendar"),
    }
    if !config.enabled {
        return None;
    }
    let listener = match stremio::bind(config.port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(port = config.port, error = %e, "the Stremio addon could not listen");
            let message = format!(
                "port {} on 127.0.0.1 could not be opened (in use?); choose another port",
                config.port
            );
            set(&|s| s.error = Some(message.clone()));
            return None;
        }
    };
    tracing::info!(port = config.port, "Stremio addon listening on 127.0.0.1");
    set(&|s| s.listening = true);
    let (tx, rx) = mpsc::channel(64);
    let counters: Arc<dyn stremio::Counters> = ctx.state.clone();
    let resend = Arc::new(tokio::sync::Notify::new());
    let (calendar_tx, calendar) = if config.calendar {
        let (tx, rx) = mpsc::channel(8);
        (
            Some(tx),
            Some(tokio::spawn(stremio_calendar(ctx.clone(), rx))),
        )
    } else {
        (None, None)
    };
    Some(StremioTasks {
        listener: tokio::spawn(stremio::serve(
            listener,
            config.port,
            tx,
            calendar_tx,
            counters,
        )),
        player: tokio::spawn(stremio_player(
            ctx.clone(),
            rx,
            config.cinemeta,
            resend.clone(),
        )),
        calendar,
        resend,
    })
}

// ---------------------------------------------------------------- Stremio calendar (ADR 0012)

/// Cinemeta's dates of a show are asked again after this long.
const CALENDAR_EVERY_MS: i64 = 86_400_000;
/// After a failed fetch: wait this long, doubling up to the maximum.
const CALENDAR_BACKOFF_MIN: Duration = Duration::from_secs(60);
const CALENDAR_BACKOFF_MAX: Duration = Duration::from_secs(6 * 3600);
/// Shows per Cinemeta request (keeps each answer small).
const CALENDAR_BATCH: usize = 20;

/// Keeps the shows Stremio sends and their episode dates. Waits on the
/// listener's channel and, only while there are shows, on one timer: the
/// next daily refresh or the backoff after a failure. Failures keep the
/// old dates.
async fn stremio_calendar(ctx: Arc<Ctx>, mut rx: mpsc::Receiver<stremio::CalendarIds>) {
    let mut backoff: Option<Duration> = None;
    let mut retry_at: Option<tokio::time::Instant> = None;
    loop {
        let next = match retry_at {
            Some(at) => Some(at),
            None => match db(&ctx.writer, |c| {
                calendar_store::next_due(c, CALENDAR_EVERY_MS)
            })
            .await
            {
                Ok(due) => due.map(|due| {
                    let wait = u64::try_from(due.saturating_sub(ctx.now())).unwrap_or(0);
                    tokio::time::Instant::now() + Duration::from_millis(wait)
                }),
                Err(StorageError::WriterStopped) => return,
                Err(e) => {
                    tracing::warn!(error = %e, "could not read the Stremio calendar");
                    Some(tokio::time::Instant::now() + CALENDAR_BACKOFF_MAX)
                }
            },
        };
        let received = tokio::select! {
            msg = rx.recv() => match msg {
                Some(ids) => Some(ids),
                None => return,
            },
            () = async {
                match next {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => None,
        };
        if let Some(ids) = received {
            let now = ctx.now();
            let count = ids.ids.len();
            let stored = db(&ctx.writer, move |c| {
                let changed = if ids.replace {
                    calendar_store::replace_shows(c, &ids.ids, now)?
                } else {
                    calendar_store::add_shows(c, &ids.ids, now)?
                };
                Ok((changed, calendar_store::show_count(c)?))
            })
            .await;
            let changed = match stored {
                Ok((changed, shows)) => {
                    let mut s = ctx
                        .state
                        .stremio
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    s.calendar_shows = shows;
                    s.calendar_received_utc_ms = Some(now);
                    changed
                }
                Err(StorageError::WriterStopped) => return,
                Err(e) => {
                    tracing::warn!(error = %e, "could not keep the Stremio calendar");
                    false
                }
            };
            tracing::debug!(count, changed, "Stremio sent its calendar");
            // Only a changed set is fetched at once (and not while backing
            // off); otherwise the timer decides.
            if !changed || retry_at.is_some() {
                continue;
            }
        }
        match refresh_calendar(&ctx).await {
            Ok(shows) => {
                tracing::debug!(shows, "Stremio calendar dates fetched");
                backoff = None;
                retry_at = None;
            }
            Err(e) => {
                let wait =
                    backoff.map_or(CALENDAR_BACKOFF_MIN, |b| (b * 2).min(CALENDAR_BACKOFF_MAX));
                tracing::info!(error = %e, retry_in_s = wait.as_secs(), "could not fetch the Stremio calendar dates");
                backoff = Some(wait);
                retry_at = Some(tokio::time::Instant::now() + jitter(wait));
            }
        }
    }
}

/// Ask Cinemeta for the shows that are due; returns how many were asked.
async fn refresh_calendar(ctx: &Ctx) -> Result<usize, String> {
    let now = ctx.now();
    let due = db(&ctx.writer, move |c| {
        calendar_store::shows_due(c, now - CALENDAR_EVERY_MS)
    })
    .await
    .map_err(|e| e.to_string())?;
    if due.is_empty() {
        return Ok(0);
    }
    let base = ctx.cinemeta.as_ref().map_err(ToString::to_string)?;
    for chunk in due.chunks(CALENDAR_BATCH) {
        let shows = stremio::cinemeta_calendar(base, chunk, now)
            .await
            .map_err(|e| e.to_string())?;
        let chunk = chunk.to_vec();
        db(&ctx.writer, move |c| {
            let mut unknown = Vec::new();
            for id in chunk {
                match shows.iter().find(|s| s.imdb == id) {
                    Some(show) => calendar_store::store_episodes(
                        c,
                        &show.imdb,
                        show.name.as_deref(),
                        &show.episodes,
                        now,
                    )?,
                    None => unknown.push(id),
                }
            }
            // Cinemeta does not know them: asked again a day later.
            calendar_store::mark_fetched(c, &unknown, now)
        })
        .await
        .map_err(|e| e.to_string())?;
    }
    Ok(due.len())
}

struct StremioWatch {
    video: stremio::VideoId,
    item: crate::media::classify::MediaItem,
    playing: bool,
    deadline: tokio::time::Instant,
}

/// Stremio's player state from its events. Stremio sends no heartbeat, so
/// a playing item ends on its own when its remaining length has passed
/// (plus 2 min), or after 4 h if the length is unknown; a paused one after
/// 6 h.
async fn stremio_player(
    ctx: Arc<Ctx>,
    mut rx: mpsc::Receiver<stremio::PlayerEvent>,
    cinemeta: bool,
    resend: Arc<tokio::sync::Notify>,
) {
    enum Wake {
        Event(stremio::PlayerEvent),
        Deadline,
        Resend,
    }
    let mut current: Option<StremioWatch> = None;
    let mut ids_without_name: HashSet<String> = HashSet::new();
    loop {
        let deadline = current.as_ref().map(|w| w.deadline);
        let wake = tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => Wake::Event(ev),
                None => return,
            },
            () = resend.notified() => Wake::Resend,
            () = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => Wake::Deadline,
        };
        let now = tokio::time::Instant::now();
        match wake {
            Wake::Resend => {}
            Wake::Deadline => current = None,
            Wake::Event(ev) => {
                let same = current.as_ref().is_some_and(|w| w.video == ev.video);
                match ev.action {
                    // Stop ends whatever plays (the player closed).
                    stremio::Action::Stop => current = None,
                    stremio::Action::Start | stremio::Action::Pause => {
                        let playing = ev.action == stremio::Action::Start;
                        if !same {
                            let item =
                                stremio_item(&ctx, &ev.video, cinemeta, &mut ids_without_name)
                                    .await;
                            current = item.map(|item| StremioWatch {
                                video: ev.video.clone(),
                                item,
                                playing,
                                deadline: now,
                            });
                        }
                        if let Some(w) = current.as_mut() {
                            w.playing = playing;
                            let left = match (ev.duration_ms, ev.current_ms) {
                                (Some(d), Some(c)) if d > c => Some(d - c),
                                _ => None,
                            };
                            w.deadline = now
                                + if playing {
                                    left.map_or(Duration::from_secs(4 * 3600), |ms| {
                                        Duration::from_millis(ms.min(12 * 3_600_000))
                                            + Duration::from_secs(120)
                                    })
                                } else {
                                    Duration::from_secs(6 * 3600)
                                };
                        }
                    }
                }
            }
        }
        let list: Vec<RemoteSession> = current
            .iter()
            .map(|w| RemoteSession {
                key: "player".into(),
                item: w.item.clone(),
                playing: w.playing,
                device: None,
            })
            .collect();
        ctx.send_sessions(STREMIO_SOURCE, STREMIO_NAME, "stremio", list);
    }
}

/// The item of a Stremio video: named through the cache / Cinemeta when
/// that is switched on, else by its IMDb id.
async fn stremio_item(
    ctx: &Ctx,
    video: &stremio::VideoId,
    cinemeta: bool,
    failed: &mut HashSet<String>,
) -> Option<crate::media::classify::MediaItem> {
    if !cinemeta || failed.contains(&video.imdb) {
        return stremio::video_item(video, None);
    }
    let imdb = video.imdb.clone();
    let now = ctx.now();
    let cached = db(&ctx.writer, move |c| store::get_title(c, &imdb))
        .await
        .ok()
        .flatten();
    let week = 7 * 86_400_000;
    let title = match cached {
        Some((Some(name), year, _)) => Some((name, year)),
        Some((None, _, fetched)) if now - fetched < week => None,
        _ => {
            let series = video.episode.is_some();
            let looked_up = match ctx.cinemeta.as_ref() {
                Ok(base) => tokio::time::timeout(
                    Duration::from_secs(4),
                    stremio::cinemeta(base, &video.imdb, series),
                )
                .await
                .unwrap_or(Err(NetError::Timeout)),
                Err(e) => Err(e.clone()),
            };
            match looked_up {
                Ok(found) => {
                    let imdb = video.imdb.clone();
                    let store_found = found.clone();
                    let _ = db(&ctx.writer, move |c| {
                        store::put_title(
                            c,
                            &imdb,
                            series,
                            store_found.as_ref().map(|(n, _)| n.as_str()),
                            store_found.as_ref().and_then(|(_, y)| *y),
                            now,
                        )
                    })
                    .await;
                    found
                }
                Err(e) => {
                    tracing::debug!(error = %e, "Cinemeta lookup failed");
                    failed.insert(video.imdb.clone());
                    None
                }
            }
        }
    };
    stremio::video_item(video, title.as_ref().map(|(n, y)| (n.as_str(), *y)))
}

#[cfg(test)]
mod tests;
