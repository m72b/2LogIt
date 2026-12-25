//! Live music services (Feature 8b, ADR 0008): Spotify (recently played)
//! and Last.fm (scrobbles).
//!
//! One thread (`2logit-music`) runs a current-thread tokio runtime with one
//! worker task per enabled, signed-in account, the Spotify sign-ins and the
//! IPC requests. A worker syncs at start (engine start, sign-in, resume,
//! "Sync now") and then every [`MusicConfig::sync_every`] (30 min); between
//! syncs it waits on a timer. Database work goes through the writer.
//! Secrets are decrypted only for the sync or request that needs them.

// The error variant of the request helpers is the IPC answer itself.
#![allow(clippy::result_large_err)]

pub mod lastfm;
pub mod spotify;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use tokio::sync::{Notify, mpsc, oneshot};
use twologit_core::query::{
    MediaNowPlaying, MediaType, MusicBackfill, MusicNowPlaying, MusicServiceKind,
    MusicServiceRecord, MusicServiceState, MusicServiceTest, MusicSyncCounts, SpotifySignIn,
    SpotifySignInState, SpotifySignInStatus,
};
use twologit_core::secret::SecretString;
use twologit_core::{Confidence, MetaKey, TzOffsetMin, UtcMillis};
use twologit_ipc::{ErrorCode, MusicServiceCommand, QueryFuture, Response};
use twologit_storage::file_imports::SubjectCache;
use twologit_storage::music_services::{
    self as store, Backfill, NewService, Progress, ServicePlay, ServiceRow,
};
use twologit_storage::{Clock, Error as StorageError, WriterClient};

use crate::media::classify;
use crate::servers::net::{BaseUrl, NetError};
use crate::servers::secret;
use lastfm::LfmError;
use spotify::ApiError;

/// After a refused Spotify sign-in: retry after this long, and forget the
/// tokens only when refused again at least this long after the first time.
const AUTH_RETRY: Duration = Duration::from_secs(300);
/// "Sync now" at most this often.
const SYNC_NOW_MIN: Duration = Duration::from_secs(5);
/// Plays shorter than this are not stored (7a's rule).
const MIN_PLAY_MS: i64 = 30_000;
/// Without a known length, a scrobble lasts until the next one, at most this.
const MAX_GAP_MS: i64 = 10 * 60_000;
/// The incremental Last.fm read starts this long (seconds) before the
/// newest stored scrobble (late scrobbles).
const LATE_SCROBBLES_S: i64 = 3 * 86_400;
/// Last.fm's "now playing" is shown this long after it was seen.
const NOW_PLAYING_FOR_MS: i64 = 10 * 60_000;

/// Endpoints and limits. Production values are fixed; tests point the
/// endpoints at local fakes (only in code, never from IPC or config).
#[derive(Debug, Clone)]
pub struct MusicConfig {
    /// `https://accounts.spotify.com`.
    pub spotify_accounts: String,
    /// `https://api.spotify.com`.
    pub spotify_api: String,
    /// `https://ws.audioscrobbler.com`.
    pub lastfm_api: String,
    /// Automatic sync interval (30 min).
    pub sync_every: Duration,
    /// Spacing of Last.fm requests (1 s).
    pub lastfm_min_interval: Duration,
    /// First retry delay after a temporary Last.fm error (5 s; doubled, and
    /// x12 for a rate limit).
    pub lastfm_backoff: Duration,
    /// Stop importing Last.fm data at this estimated size (90 MB; Last.fm's
    /// terms allow 100 MB).
    pub lastfm_cap_bytes: u64,
    /// Scrobbles per page (200).
    pub lastfm_page_limit: u32,
    /// How long the Spotify sign-in listener waits (5 min).
    pub sign_in_timeout: Duration,
    /// The registered Spotify callback port. Test fixtures can use 0.
    pub spotify_callback_port: u16,
}

impl Default for MusicConfig {
    fn default() -> Self {
        Self {
            spotify_accounts: "https://accounts.spotify.com".into(),
            spotify_api: "https://api.spotify.com".into(),
            lastfm_api: "https://ws.audioscrobbler.com".into(),
            sync_every: Duration::from_secs(30 * 60),
            lastfm_min_interval: Duration::from_secs(1),
            lastfm_backoff: Duration::from_secs(5),
            lastfm_cap_bytes: 90_000_000,
            lastfm_page_limit: lastfm::PAGE_LIMIT,
            sign_in_timeout: Duration::from_secs(300),
            spotify_callback_port: spotify::CALLBACK_PORT,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Live {
    syncing: bool,
    /// Bumped at the end of every sync (lets "Sync now" wait for it).
    generation: u64,
    next_sync_ms: Option<UtcMillis>,
    rate_limited_until_ms: Option<UtcMillis>,
    quota_exceeded: bool,
    capped: bool,
    stored_bytes: Option<u64>,
    pages_total: Option<u32>,
    scrobbles_total: Option<u64>,
    lengths_looked_up: u64,
    now_playing: Option<(MusicNowPlaying, UtcMillis)>,
    last_sync_now: Option<Instant>,
}

struct SignIn {
    service_id: i64,
    state: SpotifySignInState,
    message: Option<String>,
    expires_ms: UtcMillis,
    task: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Default)]
struct State {
    live: Mutex<HashMap<i64, Live>>,
    sign_ins: Mutex<HashMap<i64, SignIn>>,
    next_sign_in: AtomicI64,
}

impl State {
    fn update<R>(&self, id: i64, f: impl FnOnce(&mut Live) -> R) -> R {
        f(self
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id)
            .or_default())
    }

    fn get(&self, id: i64) -> Live {
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
            .unwrap_or_default()
    }
}

enum Msg {
    Request(MusicServiceCommand, oneshot::Sender<Response>),
    /// (Re)start the worker of an account (it syncs at once).
    Restart(i64),
    StopWorker(i64),
    /// Wake every worker (sync now / back from sleep).
    WakeAll,
    Stop,
}

struct Ctx {
    writer: WriterClient,
    clock: Arc<dyn Clock>,
    config: MusicConfig,
    accounts: Result<BaseUrl, NetError>,
    api: Result<BaseUrl, NetError>,
    lastfm: Result<BaseUrl, NetError>,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
    state: Arc<State>,
    tx: mpsc::UnboundedSender<Msg>,
    throttle: lastfm::Throttle,
    cache: lastfm::HttpCache,
    wakes: Mutex<HashMap<i64, Arc<Notify>>>,
    /// One Spotify token refresh at a time per account.
    token_locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
}

impl Ctx {
    fn now(&self) -> UtcMillis {
        self.clock.now_ms()
    }

    fn wake(&self, id: i64) -> bool {
        match self
            .wakes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
        {
            Some(n) => {
                n.notify_one();
                true
            }
            None => false,
        }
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

/// Cheap, cloneable handle to the music service.
#[derive(Clone)]
pub struct MusicControl {
    tx: mpsc::UnboundedSender<Msg>,
    state: Arc<State>,
    clock: Arc<dyn Clock>,
}

impl MusicControl {
    pub fn request(&self, command: MusicServiceCommand) -> QueryFuture {
        let (tx, rx) = oneshot::channel();
        let queued = self.tx.send(Msg::Request(command, tx)).is_ok();
        Box::pin(async move {
            if !queued {
                return unavailable("music services are not running");
            }
            match tokio::time::timeout(Duration::from_secs(33), rx).await {
                Ok(Ok(r)) => r,
                _ => unavailable("the request did not finish in time"),
            }
        })
    }

    /// Back from sleep: sync every account now.
    pub fn resume(&self) {
        let _ = self.tx.send(Msg::WakeAll);
    }

    /// What Last.fm reports as playing now (for `media_status`).
    pub fn now_playing(&self) -> Vec<MediaNowPlaying> {
        let now = self.clock.now_ms();
        self.state
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter_map(|l| l.now_playing.as_ref())
            .filter(|(_, seen)| now - *seen < NOW_PLAYING_FOR_MS)
            .map(|(n, _)| MediaNowPlaying {
                detection: "lastfm".into(),
                app: None,
                device: Some("Last.fm".into()),
                media_type: MediaType::Music,
                name: format!("{} - {}", n.artist, n.title),
                playing: true,
                counted: false,
                played_ms: 0,
                playing_since_utc_ms: Some(n.seen_since_utc_ms),
            })
            .collect()
    }
}

/// The running service (stopped with the media servers, before the
/// providers and the writer).
pub struct Music {
    control: MusicControl,
    thread: Option<JoinHandle<()>>,
}

impl Music {
    pub fn start(
        config: MusicConfig,
        writer: WriterClient,
        clock: Arc<dyn Clock>,
    ) -> std::io::Result<Self> {
        Self::start_with_tz(config, writer, clock, crate::clock::tz_offset_at)
    }

    pub fn start_with_tz(
        config: MusicConfig,
        writer: WriterClient,
        clock: Arc<dyn Clock>,
        tz_at: fn(UtcMillis) -> TzOffsetMin,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let state = Arc::new(State::default());
        let ctx = Arc::new(Ctx {
            writer,
            clock: clock.clone(),
            accounts: BaseUrl::parse(&config.spotify_accounts),
            api: BaseUrl::parse(&config.spotify_api),
            lastfm: BaseUrl::parse(&config.lastfm_api),
            throttle: lastfm::Throttle::new(config.lastfm_min_interval),
            cache: lastfm::HttpCache::default(),
            config,
            tz_at,
            state: state.clone(),
            tx: tx.clone(),
            wakes: Mutex::new(HashMap::new()),
            token_locks: Mutex::new(HashMap::new()),
        });
        let thread = std::thread::Builder::new()
            .name("2logit-music".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::error!(error = %e, "music services: no runtime");
                        return;
                    }
                };
                runtime.block_on(main_loop(ctx, rx));
                runtime.shutdown_timeout(Duration::from_millis(500));
            })?;
        Ok(Self {
            control: MusicControl { tx, state, clock },
            thread: Some(thread),
        })
    }

    pub fn control(&self) -> MusicControl {
        self.control.clone()
    }

    pub fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = self.control.tx.send(Msg::Stop);
            if thread.join().is_err() {
                tracing::error!("the music service thread panicked");
            }
        }
    }
}

impl Drop for Music {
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
            tracing::error!(error = %other, "music service request failed");
            Response::error(
                ErrorCode::Internal,
                "the request failed; see the engine log",
            )
        }
    }
}

// ---------------------------------------------------------------- main loop

async fn main_loop(ctx: Arc<Ctx>, mut rx: mpsc::UnboundedReceiver<Msg>) {
    let mut workers: HashMap<i64, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut requests = tokio::task::JoinSet::new();
    match db(&ctx.writer, |c| store::list_services(c)).await {
        Ok(rows) => {
            for row in rows {
                if row.enabled && row.has_secret {
                    workers.insert(row.id, spawn_worker(&ctx, row.id));
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "could not read the music services"),
    }
    loop {
        let message = tokio::select! {
            message = rx.recv() => message,
            _ = requests.join_next(), if !requests.is_empty() => continue,
        };
        match message {
            None | Some(Msg::Stop) => break,
            Some(Msg::Request(command, reply)) => {
                let ctx = ctx.clone();
                requests.spawn(async move {
                    let _ = reply.send(handle(&ctx, command).await);
                });
            }
            Some(Msg::Restart(id)) => {
                if let Some(task) = workers.remove(&id) {
                    task.abort();
                }
                ctx.state.update(id, |l| l.syncing = false);
                workers.insert(id, spawn_worker(&ctx, id));
            }
            Some(Msg::StopWorker(id)) => {
                if let Some(task) = workers.remove(&id) {
                    task.abort();
                }
                ctx.wakes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                ctx.state.update(id, |l| {
                    l.syncing = false;
                    l.next_sync_ms = None;
                    l.now_playing = None;
                });
            }
            Some(Msg::WakeAll) => {
                for id in workers.keys() {
                    ctx.wake(*id);
                }
            }
        }
    }
    requests.shutdown().await;
    for task in workers.values() {
        task.abort();
    }
    for (_, task) in workers {
        let _ = task.await;
    }
    let sign_ins = std::mem::take(
        &mut *ctx
            .state
            .sign_ins
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
    );
    for (_, s) in sign_ins {
        if let Some(t) = s.task {
            t.abort();
        }
    }
    // Let a token refresh in flight store its (rotated) tokens before the
    // runtime goes away (bounded: the refresh has a 15 s deadline).
    let locks: Vec<_> = ctx
        .token_locks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    let _ = tokio::time::timeout(Duration::from_secs(20), async {
        for lock in locks {
            let _guard = lock.lock().await;
        }
    })
    .await;
}

fn spawn_worker(ctx: &Arc<Ctx>, id: i64) -> tokio::task::JoinHandle<()> {
    let wake = Arc::new(Notify::new());
    ctx.wakes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id, wake.clone());
    tokio::spawn(worker(ctx.clone(), id, wake))
}

/// What a sync asks the worker to do next.
enum Next {
    After(Duration),
    /// No (usable) secret, switched off or removed: the worker ends; a
    /// sign-in / configure / enable restarts it.
    Stop,
}

/// Clears `syncing` however the sync ends.
struct SyncingGuard<'a> {
    state: &'a State,
    id: i64,
}

impl Drop for SyncingGuard<'_> {
    fn drop(&mut self) {
        self.state.update(self.id, |l| {
            l.syncing = false;
            l.generation += 1;
        });
    }
}

async fn worker(ctx: Arc<Ctx>, id: i64, wake: Arc<Notify>) {
    let mut first_refusal = Refusals::default();
    let mut delay = Duration::ZERO;
    loop {
        if !delay.is_zero() {
            let next = ctx.now() + delay.as_millis() as i64;
            ctx.state.update(id, |l| l.next_sync_ms = Some(next));
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = wake.notified() => {}
            }
        }
        ctx.state.update(id, |l| {
            l.syncing = true;
            l.next_sync_ms = None;
        });
        let next = {
            let _guard = SyncingGuard {
                state: &ctx.state,
                id,
            };
            sync_once(&ctx, id, &mut first_refusal).await
        };
        match next {
            Next::After(d) => delay = d.max(Duration::from_millis(1)),
            Next::Stop => {
                ctx.state.update(id, |l| l.next_sync_ms = None);
                return;
            }
        }
    }
}

async fn sync_once(ctx: &Arc<Ctx>, id: i64, first_refusal: &mut Refusals) -> Next {
    // Honour Retry-After also when woken early ("Sync now", resume).
    if let Some(until) = ctx.state.get(id).rate_limited_until_ms {
        let left = until - ctx.now();
        if left > 0 {
            return Next::After(Duration::from_millis(left as u64));
        }
    }
    let loaded = db(&ctx.writer, move |c| {
        Ok((store::get_service(c, id)?, store::load_secret(c, id)?))
    })
    .await;
    let (row, blob) = match loaded {
        Ok((Some(row), Some(blob))) if row.enabled => (row, blob),
        Ok(_) | Err(StorageError::WriterStopped) => return Next::Stop,
        Err(e) => {
            tracing::warn!(error = %e, "could not load a music service");
            return Next::After(ctx.config.sync_every);
        }
    };
    let secret = match secret::unprotect(&blob) {
        Ok(s) => s,
        Err(m) => {
            let now = ctx.now();
            let _ = db(&ctx.writer, move |c| {
                store::set_auth_failed(c, id, true, &m, now)
            })
            .await;
            return Next::Stop;
        }
    };
    match row.kind {
        MusicServiceKind::Spotify => spotify_sync(ctx, &row, secret, first_refusal).await,
        MusicServiceKind::Lastfm => lastfm_sync(ctx, &row, secret).await,
    }
}

async fn record(ctx: &Ctx, id: i64, error: Option<String>, counts: MusicSyncCounts) {
    let now = ctx.now();
    let result = db(&ctx.writer, move |c| {
        store::record_sync(c, id, error.as_deref(), &counts, now)
    })
    .await;
    if let Err(e) = result {
        tracing::warn!(error = %e, "could not record a music sync");
    }
}

fn add_counts(counts: &mut MusicSyncCounts, c: &store::PlayCounts) {
    counts.last_inserted += c.inserted;
    counts.last_already_present += c.already_present;
    counts.last_skipped_live += c.skipped_live;
    counts.last_skipped_duplicate += c.skipped_duplicate;
    counts.last_replaced += c.replaced;
    counts.last_skipped_invalid += c.skipped_invalid;
}

fn fresh_counts(row: &ServiceRow) -> MusicSyncCounts {
    MusicSyncCounts {
        imported: row.counts.imported,
        lengths_looked_up: row.counts.lengths_looked_up,
        ..MusicSyncCounts::default()
    }
}

async fn finish_counts(ctx: &Ctx, row: &ServiceRow, counts: &mut MusicSyncCounts) {
    let (kind, id) = (row.kind, row.id);
    if let Ok(n) = db(&ctx.writer, move |c| store::play_count(c, kind, id)).await {
        counts.imported = n;
    }
}

// ---------------------------------------------------------------- Spotify

async fn store_tokens(ctx: &Ctx, id: i64, tokens: &spotify::Tokens) {
    let secret = tokens.to_secret();
    let blob = match secret::protect(&secret) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(service_id = id, error = %e, "could not encrypt refreshed Spotify tokens");
            return;
        }
    };
    drop(secret);
    let now = ctx.now();
    if let Err(e) = db(&ctx.writer, move |c| {
        store::update_secret(c, id, &blob, now)
    })
    .await
    {
        tracing::error!(service_id = id, error = %e, "could not store refreshed Spotify tokens");
    }
}

/// The account's token lock (one refresh / sign-in store at a time).
fn token_lock(ctx: &Ctx, id: i64) -> Arc<tokio::sync::Mutex<()>> {
    ctx.token_locks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(id)
        .or_default()
        .clone()
}

/// A fresh access token (refreshed and stored if needed). `failed`: an
/// access token Spotify just refused (refresh even if it looks fresh).
///
/// Refreshes of one account are serialised and always start from the stored
/// tokens, so a sync and a test running at once cannot use a refresh token
/// the other one already rotated. The load / refresh / store runs as its own
/// task holding the account's lock: a worker aborted while waiting (restart,
/// switch-off, removal) cannot drop a rotated refresh token between
/// Spotify's answer and the database (review finding 2); shutdown waits for
/// such a task.
async fn spotify_tokens(
    ctx: &Arc<Ctx>,
    row: &ServiceRow,
    failed: Option<&str>,
) -> Result<spotify::Tokens, ApiError> {
    let guard = token_lock(ctx, row.id).lock_owned().await;
    let task_ctx = ctx.clone();
    let row = row.clone();
    let failed = failed.map(str::to_owned);
    let task = tokio::spawn(async move {
        let result = load_or_refresh(&task_ctx, &row, failed.as_deref()).await;
        drop(guard);
        result
    });
    task.await.unwrap_or_else(|_| {
        Err(ApiError::Net(NetError::Protocol(
            "the token refresh was interrupted".into(),
        )))
    })
}

async fn load_or_refresh(
    ctx: &Ctx,
    row: &ServiceRow,
    failed: Option<&str>,
) -> Result<spotify::Tokens, ApiError> {
    let id = row.id;
    let damaged = || ApiError::Auth("the stored Spotify sign-in is damaged; sign in again".into());
    let (current, blob) = db(&ctx.writer, move |c| {
        Ok((store::get_service(c, id)?, store::load_secret(c, id)?))
    })
    .await
    .map_err(|_| ApiError::Net(NetError::Protocol("the database is not available".into())))?;
    let client_id = current
        .and_then(|service| service.client_id)
        .ok_or_else(|| ApiError::Auth("signed out".into()))?;
    if row.client_id.as_deref() != Some(client_id.as_str()) {
        return Err(ApiError::Net(NetError::Protocol(
            "the Spotify Client ID changed".into(),
        )));
    }
    let blob = blob.ok_or_else(|| ApiError::Auth("signed out".into()))?;
    let secret = secret::unprotect(&blob).map_err(|_| damaged())?;
    let tokens = spotify::Tokens::from_secret(&secret).ok_or_else(damaged)?;
    drop(secret);
    if failed != Some(tokens.access.as_str()) && tokens.fresh(ctx.now()) {
        return Ok(tokens);
    }
    let accounts = ctx
        .accounts
        .as_ref()
        .map_err(|e| ApiError::Net(e.clone()))?;
    let fresh = spotify::refresh(accounts, &client_id, &tokens, ctx.now()).await?;
    store_tokens(ctx, row.id, &fresh).await;
    Ok(fresh)
}

async fn spotify_sync(
    ctx: &Arc<Ctx>,
    row: &ServiceRow,
    secret: SecretString,
    first_refusal: &mut Refusals,
) -> Next {
    let id = row.id;
    let mut counts = fresh_counts(row);
    let Ok(api) = ctx.api.as_ref() else {
        return Next::Stop;
    };
    // The stored tokens are read again under the refresh lock.
    drop(secret);
    let read = async {
        let mut tokens = spotify_tokens(ctx, row, None).await?;
        match spotify::recently_played(api, &tokens.access, row.cursor_utc_ms).await {
            Err(ApiError::Auth(_)) => {
                // Expired early or revoked: refresh once and try again.
                tokens = spotify_tokens(ctx, row, Some(&tokens.access)).await?;
                spotify::recently_played(api, &tokens.access, row.cursor_utc_ms).await
            }
            other => other,
        }
    };
    let result = read.await;
    match result {
        Ok((list, invalid)) => {
            *first_refusal = Refusals::default();
            ctx.state.update(id, |l| {
                l.rate_limited_until_ms = None;
                l.quota_exceeded = false;
            });
            if row.status == "auth_failed" {
                let now = ctx.now();
                let _ = db(&ctx.writer, move |c| store::mark_signed_in(c, id, now)).await;
            }
            let cursor = list.iter().map(|p| p.played_at_ms).max();
            let tz_at = ctx.tz_at;
            let (plays, skipped) = spotify::to_plays(list, row.cursor_utc_ms, &tz_at);
            counts.last_skipped_short = skipped.short;
            counts.last_skipped_invalid = invalid + skipped.invalid;
            let now = ctx.now();
            let applied = db(&ctx.writer, move |c| {
                let mut cache = SubjectCache::new();
                store::apply_plays(
                    c,
                    id,
                    &plays,
                    Progress {
                        cursor_utc_ms: cursor,
                        backfill: None,
                    },
                    &mut cache,
                    now,
                )
            })
            .await;
            match applied {
                Ok(c) => add_counts(&mut counts, &c),
                Err(StorageError::NotFound(_) | StorageError::WriterStopped) => return Next::Stop,
                Err(e) => {
                    tracing::warn!(error = %e, "could not store Spotify plays");
                    record(ctx, id, Some("could not store the plays".into()), counts).await;
                    return Next::After(ctx.config.sync_every);
                }
            }
            finish_counts(ctx, row, &mut counts).await;
            tracing::info!(
                service_id = id,
                inserted = counts.last_inserted,
                skipped_live = counts.last_skipped_live,
                duplicate = counts.last_skipped_duplicate,
                replaced = counts.last_replaced,
                "Spotify synced"
            );
            record(ctx, id, None, counts).await;
            Next::After(ctx.config.sync_every)
        }
        Err(e) => spotify_failed(ctx, id, e, counts, first_refusal).await,
    }
}

/// Refusals of a secret since it last worked.
#[derive(Debug, Default, Clone, Copy)]
struct Refusals {
    first: Option<Instant>,
    count: u32,
}

/// The tokens are forgotten only after this many refusals ...
const FORGET_AFTER_REFUSALS: u32 = 3;
/// ... spread over at least this long (review nit 1: a Spotify outage that
/// answers 400/401 for a few minutes must not cost the sign-in).
const FORGET_AFTER: Duration = Duration::from_secs(30 * 60);

/// Record a refused secret: `true` = forget it now.
fn auth_refused(r: &mut Refusals, now: Instant) -> bool {
    let first = *r.first.get_or_insert(now);
    r.count += 1;
    r.count >= FORGET_AFTER_REFUSALS && now.saturating_duration_since(first) >= FORGET_AFTER
}

async fn spotify_failed(
    ctx: &Ctx,
    id: i64,
    e: ApiError,
    counts: MusicSyncCounts,
    first_refusal: &mut Refusals,
) -> Next {
    let message = e.to_string();
    match e {
        ApiError::Auth(_) => {
            let forget = auth_refused(first_refusal, Instant::now());
            tracing::warn!(service_id = id, forget, "Spotify refused the sign-in");
            let now = ctx.now();
            let text = if forget {
                format!("{message}; sign in again")
            } else {
                format!("{message}; retrying in a few minutes")
            };
            let _ = db(&ctx.writer, move |c| {
                store::set_auth_failed(c, id, forget, &text, now)
            })
            .await;
            if forget {
                Next::Stop
            } else {
                Next::After(AUTH_RETRY)
            }
        }
        ApiError::RateLimited {
            retry_after_s,
            quota,
        } => {
            let until = ctx.now() + retry_after_s as i64 * 1000;
            ctx.state.update(id, |l| {
                l.rate_limited_until_ms = Some(until);
                l.quota_exceeded = quota;
            });
            tracing::info!(service_id = id, retry_after_s, quota, "Spotify rate limit");
            record(ctx, id, Some(message), counts).await;
            Next::After(Duration::from_secs(retry_after_s))
        }
        ApiError::Forbidden | ApiError::Net(_) => {
            tracing::info!(service_id = id, error = %message, "Spotify sync failed");
            record(ctx, id, Some(message), counts).await;
            Next::After(ctx.config.sync_every)
        }
    }
}

// ---------------------------------------------------------------- Last.fm

/// Retry a Last.fm call on temporary errors and rate limits with backoff
/// (temporary: 3 retries from `lastfm_backoff`, doubling; rate limit: 5
/// retries from 12 x `lastfm_backoff`, doubling).
async fn lfm_retry<T, F, Fut>(ctx: &Ctx, id: i64, mut f: F) -> Result<T, LfmError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, LfmError>>,
{
    let mut temporary = 0u32;
    let mut limited = 0u32;
    loop {
        match f().await {
            Err(LfmError::Temporary(m)) if temporary < 3 => {
                let wait = ctx.config.lastfm_backoff * 2u32.pow(temporary);
                temporary += 1;
                tracing::debug!(service_id = id, error = %m, "Last.fm temporary error; retrying");
                tokio::time::sleep(wait).await;
            }
            Err(LfmError::RateLimited) if limited < 5 => {
                let wait = ctx.config.lastfm_backoff * 12 * 2u32.pow(limited);
                limited += 1;
                let until = ctx.now() + wait.as_millis() as i64;
                ctx.state
                    .update(id, |l| l.rate_limited_until_ms = Some(until));
                tracing::info!(service_id = id, "Last.fm rate limit; waiting");
                tokio::time::sleep(wait).await;
                ctx.state.update(id, |l| l.rate_limited_until_ms = None);
            }
            other => return other,
        }
    }
}

/// Look up the lengths of the page's tracks missing from the cache (one
/// throttled `track.getInfo` per unknown track, stored at once, so an
/// interrupted backfill does not ask again). Returns key -> length.
async fn page_lengths(
    ctx: &Ctx,
    id: i64,
    client: &lastfm::Client<'_>,
    scrobbles: &[lastfm::Scrobble],
) -> Result<HashMap<String, Option<i64>>, LfmError> {
    let mut wanted: Vec<(String, &lastfm::Scrobble)> = Vec::new();
    let mut seen = HashSet::new();
    for s in scrobbles {
        if let Some(item) = classify::music_item(&s.title, &s.artist, None, None) {
            let key = item.subject.canonical_key;
            if seen.insert(key.clone()) {
                wanted.push((key, s));
            }
        }
    }
    let keys: Vec<String> = wanted.iter().map(|(k, _)| k.clone()).collect();
    let mut known = db(&ctx.writer, move |c| {
        let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        store::track_lengths(c, &refs)
    })
    .await
    .map_err(|e| LfmError::Protocol(e.to_string()))?;
    for (key, s) in wanted {
        if known.contains_key(&key) {
            continue;
        }
        let length = lfm_retry(ctx, id, || {
            lastfm::track_length(client, &s.artist, &s.title)
        })
        .await;
        let length = match length {
            Ok(l) => l,
            // A track Last.fm cannot describe: no length (the gap is used).
            Err(LfmError::User(_) | LfmError::Protocol(_) | LfmError::NotFound) => None,
            Err(e) => return Err(e),
        };
        ctx.state.update(id, |l| l.lengths_looked_up += 1);
        let now = ctx.now();
        let k = key.clone();
        let _ = db(&ctx.writer, move |c| {
            store::put_track_length(c, &k, length, now)
        })
        .await;
        known.insert(key, length);
    }
    Ok(known)
}

/// Turn a page (newest first) into plays. `next_ms`: start of the scrobble
/// that followed the page's newest one (if known). Returns the plays, the
/// plays too short to keep, and the start of the page's oldest scrobble.
fn scrobble_plays(
    scrobbles: &[lastfm::Scrobble],
    lengths: &HashMap<String, Option<i64>>,
    mut next_ms: Option<UtcMillis>,
    now: UtcMillis,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
) -> (Vec<ServicePlay>, u64, u64, Option<UtcMillis>) {
    let mut plays = Vec::with_capacity(scrobbles.len());
    let (mut short, mut invalid) = (0, 0);
    for s in scrobbles {
        let start = s.uts * 1000;
        let gap = next_ms.map(|n| n - start);
        next_ms = Some(start);
        let Some(mut item) = classify::music_item(&s.title, &s.artist, None, None) else {
            invalid += 1;
            continue;
        };
        let length = lengths.get(&item.subject.canonical_key).copied().flatten();
        let duration = match (length, gap) {
            (Some(l), Some(g)) => l.min(g),
            (Some(l), None) => l.min((now - start).max(0)),
            (None, Some(g)) => g.min(MAX_GAP_MS),
            (None, None) => (now - start).clamp(0, MAX_GAP_MS),
        };
        if duration < MIN_PLAY_MS {
            short += 1;
            continue;
        }
        if let Some(album) = s.album.as_deref().map(classify::clean_text) {
            let _ = item.metadata.insert(MetaKey::Album, album);
        }
        if let Some(l) = length {
            let _ = item.metadata.insert(MetaKey::MediaLengthMs, l as u64);
        }
        let end = start + duration;
        plays.push(ServicePlay {
            external_id: lastfm::external_id(s.uts, &item.subject.canonical_key),
            subject: item.subject,
            start_ms: start,
            end_ms: end,
            start_tz_offset_min: tz_at(start),
            end_tz_offset_min: tz_at(end),
            confidence: Confidence::Estimated,
            metadata: Some(item.metadata),
        });
    }
    (plays, short, invalid, next_ms)
}

/// Why a Last.fm pass stopped early.
enum Stopped {
    Lfm(LfmError),
    Capped,
    /// Removed / engine stopping.
    Gone,
    Storage,
}

struct LfmPass<'a> {
    ctx: &'a Arc<Ctx>,
    row: &'a ServiceRow,
    client: lastfm::Client<'a>,
    user: String,
    counts: MusicSyncCounts,
    stored: u64,
    cache: SubjectCache,
}

impl LfmPass<'_> {
    async fn apply(&mut self, plays: Vec<ServicePlay>, progress: Progress) -> Result<(), Stopped> {
        let id = self.row.id;
        let now = self.ctx.now();
        let mut cache = std::mem::take(&mut self.cache);
        let result = db(&self.ctx.writer, move |c| {
            let r = store::apply_plays(c, id, &plays, progress, &mut cache, now);
            r.map(|counts| (counts, cache))
        })
        .await;
        match result {
            Ok((c, cache)) => {
                self.cache = cache;
                add_counts(&mut self.counts, &c);
                self.stored += c.bytes;
                let stored = self.stored;
                self.ctx.state.update(id, |l| l.stored_bytes = Some(stored));
                Ok(())
            }
            Err(StorageError::NotFound(_) | StorageError::WriterStopped) => Err(Stopped::Gone),
            Err(e) => {
                tracing::warn!(error = %e, "could not store Last.fm plays");
                Err(Stopped::Storage)
            }
        }
    }

    fn check_cap(&self) -> Result<(), Stopped> {
        if self.stored >= self.ctx.config.lastfm_cap_bytes {
            Err(Stopped::Capped)
        } else {
            Ok(())
        }
    }

    /// New scrobbles since the cursor (newest first, all pages).
    async fn incremental(
        &mut self,
        cursor_ms: UtcMillis,
        floor_s: Option<i64>,
    ) -> Result<(), Stopped> {
        let ctx = self.ctx;
        let id = self.row.id;
        // Read again from a while before the newest stored scrobble:
        // scrobbles can arrive late with their real (older) time (offline
        // listening on a phone; Last.fm accepts them up to two weeks late,
        // most arrive within hours), and Last.fm does not document whether
        // `from` includes its bound. A scrobble read twice is recognised by
        // its external id.
        // While the backfill runs, what lies before its window is its job.
        let from_s = (cursor_ms / 1000 - LATE_SCROBBLES_S)
            .max(floor_s.unwrap_or(0))
            .max(0);
        let limit = ctx.config.lastfm_page_limit;
        let mut page = 1;
        let mut next_ms = None;
        let mut newest: Option<i64> = None;
        loop {
            self.check_cap()?;
            let client = &self.client;
            let user = self.user.as_str();
            let got = lfm_retry(ctx, id, || async move {
                let p =
                    lastfm::recent_tracks(client, user, page, Some(from_s), None, limit, page == 1)
                        .await?;
                // As in the backfill: an empty page before the last one is
                // retried, never taken as the end.
                if let Some(p) = &p {
                    if p.scrobbles.is_empty() && p.invalid == 0 && page < p.total_pages {
                        return Err(LfmError::Temporary(format!(
                            "Last.fm returned an empty page {page} of {}; trying again later",
                            p.total_pages
                        )));
                    }
                }
                Ok(p)
            })
            .await
            .map_err(Stopped::Lfm)?;
            let Some(p) = got else {
                return Ok(());
            };
            if page == 1 {
                let now = ctx.now();
                ctx.state.update(id, |l| {
                    l.now_playing = p.now_playing.as_ref().map(|(artist, title, album)| {
                        let since = match &l.now_playing {
                            Some((old, _)) if &old.artist == artist && &old.title == title => {
                                old.seen_since_utc_ms
                            }
                            _ => now,
                        };
                        (
                            MusicNowPlaying {
                                artist: artist.clone(),
                                title: title.clone(),
                                album: album.clone(),
                                seen_since_utc_ms: since,
                            },
                            now,
                        )
                    });
                });
            }
            self.counts.last_skipped_invalid += p.invalid;
            let last = page >= p.total_pages;
            if let Some(n) = p.scrobbles.iter().map(|s| s.uts).max() {
                newest = Some(newest.map_or(n, |o| o.max(n)));
            }
            let lengths = page_lengths(ctx, id, &self.client, &p.scrobbles)
                .await
                .map_err(Stopped::Lfm)?;
            let (plays, short, invalid, oldest) =
                scrobble_plays(&p.scrobbles, &lengths, next_ms, ctx.now(), ctx.tz_at);
            next_ms = oldest;
            self.counts.last_skipped_short += short;
            self.counts.last_skipped_invalid += invalid;
            let progress = Progress {
                cursor_utc_ms: if last { newest.map(|n| n * 1000) } else { None },
                backfill: None,
            };
            self.apply(plays, progress).await?;
            if last {
                return Ok(());
            }
            page += 1;
        }
    }

    /// The whole history once, newest first, page by page (resumable).
    async fn backfill(&mut self, mut b: Backfill) -> Result<(), Stopped> {
        let ctx = self.ctx;
        let id = self.row.id;
        let limit = ctx.config.lastfm_page_limit;
        let Some(to_s) = b.to_s else {
            return Ok(());
        };
        while !b.done {
            self.check_cap()?;
            let client = &self.client;
            let user = self.user.as_str();
            let page = b.page;
            // A page without any entry before the last page is a hiccup of
            // Last.fm, not the end of the history (review finding 4): it is
            // retried like a temporary error, and if it stays empty the pass
            // ends without moving on. (A page whose entries are all unusable
            // is not empty and is passed, or it would block forever.)
            let got = lfm_retry(ctx, id, || async move {
                let p = lastfm::recent_tracks(client, user, page, None, Some(to_s), limit, false)
                    .await?
                    .unwrap_or_default();
                if p.scrobbles.is_empty() && p.invalid == 0 && page < p.total_pages {
                    return Err(LfmError::Temporary(format!(
                        "Last.fm returned an empty page {page} of {}; trying again later",
                        p.total_pages
                    )));
                }
                Ok(p)
            })
            .await
            .map_err(Stopped::Lfm)?;
            let p = got;
            ctx.state.update(id, |l| {
                l.pages_total = Some(p.total_pages);
                l.scrobbles_total = Some(p.total);
            });
            self.counts.last_skipped_invalid += p.invalid;
            let lengths = page_lengths(ctx, id, &self.client, &p.scrobbles)
                .await
                .map_err(Stopped::Lfm)?;
            let (plays, short, invalid, oldest) =
                scrobble_plays(&p.scrobbles, &lengths, b.next_ms, ctx.now(), ctx.tz_at);
            self.counts.last_skipped_short += short;
            self.counts.last_skipped_invalid += invalid;
            b = Backfill {
                to_s: Some(to_s),
                page: page + 1,
                pages: Some(p.total_pages),
                next_ms: oldest.or(b.next_ms),
                done: page >= p.total_pages,
            };
            self.apply(
                plays,
                Progress {
                    cursor_utc_ms: None,
                    backfill: Some(b),
                },
            )
            .await?;
        }
        tracing::info!(
            service_id = id,
            pages = b.page - 1,
            "Last.fm backfill finished"
        );
        Ok(())
    }
}

async fn lastfm_sync(ctx: &Arc<Ctx>, row: &ServiceRow, key: SecretString) -> Next {
    let id = row.id;
    let Ok(base) = ctx.lastfm.as_ref() else {
        return Next::Stop;
    };
    let stored = match db(&ctx.writer, |c| store::lastfm_stored_bytes(c)).await {
        Ok(s) => s,
        Err(StorageError::WriterStopped) => return Next::Stop,
        Err(_) => 0,
    };
    ctx.state.update(id, |l| {
        l.stored_bytes = Some(stored);
        l.capped = false;
    });
    // The backfill window starts now, once.
    let mut backfill = row.backfill;
    let mut cursor = row.cursor_utc_ms;
    if backfill.to_s.is_none() {
        let now_s = ctx.now() / 1000;
        match db(&ctx.writer, move |c| store::start_backfill(c, id, now_s)).await {
            Ok(b) => {
                backfill = b;
                cursor = cursor.or(Some(now_s * 1000));
            }
            Err(_) => return Next::Stop,
        }
    }
    let pending = lastfm::PendingCache::default();
    let mut pass = LfmPass {
        ctx,
        row,
        client: lastfm::Client {
            base,
            key: &key,
            throttle: &ctx.throttle,
            cache: &ctx.cache,
            pending: &pending,
        },
        user: row.username.clone().unwrap_or_default(),
        counts: fresh_counts(row),
        stored,
        cache: SubjectCache::new(),
    };
    let floor = (!backfill.done)
        .then_some(backfill.to_s)
        .flatten()
        .map(|t| t - 1);
    let mut result = pass.incremental(cursor.unwrap_or(0), floor).await;
    if result.is_ok() {
        // Every page of the pass is stored: its validators may be used now.
        ctx.cache.commit(&pending);
    }
    if result.is_ok() && !backfill.done {
        ctx.state.update(id, |l| l.pages_total = backfill.pages);
        result = pass.backfill(backfill).await;
    }
    let mut counts = std::mem::take(&mut pass.counts);
    counts.lengths_looked_up = ctx.state.get(id).lengths_looked_up;
    drop(pass);
    drop(key);
    finish_counts(ctx, row, &mut counts).await;
    tracing::info!(
        service_id = id,
        inserted = counts.last_inserted,
        skipped_live = counts.last_skipped_live,
        duplicate = counts.last_skipped_duplicate,
        "Last.fm synced"
    );
    match result {
        Ok(()) => {
            record(ctx, id, None, counts).await;
            if row.status == "auth_failed" {
                let now = ctx.now();
                let _ = db(&ctx.writer, move |c| store::mark_signed_in(c, id, now)).await;
            }
            Next::After(ctx.config.sync_every)
        }
        Err(Stopped::Gone) => Next::Stop,
        Err(Stopped::Capped) => {
            ctx.state.update(id, |l| l.capped = true);
            let message = format!(
                "Stopped importing from Last.fm: the stored Last.fm data reached about {} MB \
                 (Last.fm's terms allow 100 MB)",
                ctx.config.lastfm_cap_bytes / 1_000_000
            );
            record(ctx, id, Some(message), counts).await;
            Next::After(ctx.config.sync_every)
        }
        Err(Stopped::Storage) => {
            record(ctx, id, Some("could not store the plays".into()), counts).await;
            Next::After(ctx.config.sync_every)
        }
        Err(Stopped::Lfm(LfmError::Key(m))) => {
            tracing::warn!(service_id = id, "Last.fm refused the API key");
            let now = ctx.now();
            let _ = db(&ctx.writer, move |c| {
                store::set_auth_failed(c, id, false, &m, now)
            })
            .await;
            Next::Stop
        }
        Err(Stopped::Lfm(e)) => {
            let message = e.to_string();
            tracing::info!(service_id = id, error = %message, "Last.fm sync failed");
            record(ctx, id, Some(message), counts).await;
            Next::After(ctx.config.sync_every)
        }
    }
}

// ---------------------------------------------------------------- records

fn to_record(ctx: &Ctx, row: &ServiceRow, live: &Live) -> MusicServiceRecord {
    let now = ctx.now();
    let rate_limited = live.rate_limited_until_ms.filter(|t| *t > now);
    let state = if !row.enabled {
        MusicServiceState::Off
    } else if !row.has_secret {
        if row.status == "auth_failed" {
            MusicServiceState::AuthFailed
        } else {
            MusicServiceState::SignedOut
        }
    } else if row.status == "auth_failed" {
        MusicServiceState::AuthFailed
    } else if rate_limited.is_some() {
        MusicServiceState::RateLimited
    } else if live.syncing {
        MusicServiceState::Syncing
    } else if live.capped {
        MusicServiceState::Capped
    } else if row.last_error.is_some() {
        MusicServiceState::Error
    } else {
        MusicServiceState::Idle
    };
    let lastfm = row.kind == MusicServiceKind::Lastfm;
    let mut counts = row.counts.clone();
    counts.lengths_looked_up = counts.lengths_looked_up.max(live.lengths_looked_up);
    MusicServiceRecord {
        id: row.id,
        kind: row.kind,
        display_name: row.display_name.clone(),
        client_id: row.client_id.clone(),
        username: row.username.clone(),
        account_name: row.account_name.clone(),
        signed_in: row.has_secret,
        enabled: row.enabled,
        state,
        last_error: row.last_error.clone(),
        source_id: store::source_id(row.kind, row.id),
        redirect_uri: (row.kind == MusicServiceKind::Spotify)
            .then(|| spotify::REGISTER_URI.to_owned()),
        syncing: live.syncing,
        last_sync_attempt_utc_ms: row.last_attempt_utc_ms,
        last_sync_success_utc_ms: row.last_success_utc_ms,
        next_sync_utc_ms: live.next_sync_ms,
        rate_limited_until_utc_ms: rate_limited,
        quota_exceeded: live.quota_exceeded && rate_limited.is_some(),
        backfill: lastfm.then(|| MusicBackfill {
            done: row.backfill.done,
            pages_done: row.backfill.page.saturating_sub(1),
            pages_total: row.backfill.pages.or(live.pages_total),
            scrobbles_total: live.scrobbles_total,
        }),
        stored_bytes: if lastfm { live.stored_bytes } else { None },
        cap_bytes: lastfm.then_some(ctx.config.lastfm_cap_bytes),
        counts,
        now_playing: live
            .now_playing
            .as_ref()
            .filter(|(_, seen)| now - *seen < NOW_PLAYING_FOR_MS)
            .map(|(n, _)| n.clone()),
    }
}

async fn record_of(ctx: &Ctx, id: i64) -> Result<MusicServiceRecord, Response> {
    match db(&ctx.writer, move |c| store::get_service(c, id)).await {
        Ok(Some(row)) => {
            if row.kind == MusicServiceKind::Lastfm && ctx.state.get(id).stored_bytes.is_none() {
                if let Ok(b) = db(&ctx.writer, |c| store::lastfm_stored_bytes(c)).await {
                    ctx.state.update(id, |l| l.stored_bytes = Some(b));
                }
            }
            Ok(to_record(ctx, &row, &ctx.state.get(id)))
        }
        Ok(None) => Err(Response::error(
            ErrorCode::NotFound,
            format!("music service {id} does not exist"),
        )),
        Err(e) => Err(storage_error(e)),
    }
}

async fn record_response(ctx: &Ctx, id: i64) -> Response {
    match record_of(ctx, id).await {
        Ok(r) => Response::MusicService(Box::new(r)),
        Err(r) => r,
    }
}

async fn list_response(ctx: &Ctx) -> Response {
    match db(&ctx.writer, |c| store::list_services(c)).await {
        Ok(rows) => Response::MusicServices {
            items: rows
                .iter()
                .map(|r| to_record(ctx, r, &ctx.state.get(r.id)))
                .collect(),
        },
        Err(e) => storage_error(e),
    }
}

async fn service(ctx: &Ctx, id: i64) -> Result<ServiceRow, Response> {
    match db(&ctx.writer, move |c| store::get_service(c, id)).await {
        Ok(Some(row)) => Ok(row),
        Ok(None) => Err(Response::error(
            ErrorCode::NotFound,
            format!("music service {id} does not exist"),
        )),
        Err(e) => Err(storage_error(e)),
    }
}

fn bad(message: impl Into<String>) -> Response {
    Response::error(ErrorCode::BadRequest, message)
}

fn protect_key(key: &SecretString) -> Result<Vec<u8>, Response> {
    let trimmed = SecretString::new(key.expose().trim().to_ascii_lowercase());
    store::check_api_key(trimmed.expose()).map_err(storage_error)?;
    secret::protect(&trimmed).map_err(|e| Response::error(ErrorCode::Internal, e))
}

async fn handle(ctx: &Arc<Ctx>, command: MusicServiceCommand) -> Response {
    match handle_inner(ctx, command).await {
        Ok(r) | Err(r) => r,
    }
}

async fn handle_inner(ctx: &Arc<Ctx>, command: MusicServiceCommand) -> Result<Response, Response> {
    use MusicServiceCommand as C;
    Ok(match command {
        C::List => list_response(ctx).await,
        C::Add {
            kind,
            display_name,
            client_id,
            username,
            api_key,
        } => {
            let name = display_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| match kind {
                    MusicServiceKind::Spotify => "Spotify".into(),
                    MusicServiceKind::Lastfm => "Last.fm".into(),
                });
            let now = ctx.now();
            let id = match kind {
                MusicServiceKind::Spotify => {
                    let client_id =
                        client_id.ok_or_else(|| bad("enter the Client ID of your Spotify app"))?;
                    db(&ctx.writer, move |c| {
                        store::add_service(
                            c,
                            &NewService::Spotify {
                                client_id: &client_id,
                            },
                            &name,
                            now,
                        )
                    })
                    .await
                    .map_err(storage_error)?
                }
                MusicServiceKind::Lastfm => {
                    let username = username.ok_or_else(|| bad("enter your Last.fm user name"))?;
                    let key = api_key.ok_or_else(|| bad("enter your Last.fm API key"))?;
                    let blob = protect_key(&key)?;
                    drop(key);
                    let id = db(&ctx.writer, move |c| {
                        store::add_service(
                            c,
                            &NewService::Lastfm {
                                username: &username,
                                protected_key: &blob,
                            },
                            &name,
                            now,
                        )
                    })
                    .await
                    .map_err(storage_error)?;
                    let _ = ctx.tx.send(Msg::Restart(id));
                    ctx.state.update(id, |l| l.syncing = true);
                    id
                }
            };
            tracing::info!(service_id = id, kind = kind.as_str(), "music service added");
            record_response(ctx, id).await
        }
        C::Remove { service_id } => {
            service(ctx, service_id).await?;
            let _ = ctx.tx.send(Msg::StopWorker(service_id));
            cancel_sign_ins(ctx, service_id).await;
            db(&ctx.writer, move |c| store::remove_service(c, service_id))
                .await
                .map_err(storage_error)?;
            ctx.state
                .live
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&service_id);
            list_response(ctx).await
        }
        C::SetEnabled {
            service_id,
            enabled,
        } => {
            let now = ctx.now();
            db(&ctx.writer, move |c| {
                store::set_enabled(c, service_id, enabled, now)
            })
            .await
            .map_err(storage_error)?;
            let _ = ctx.tx.send(if enabled {
                Msg::Restart(service_id)
            } else {
                Msg::StopWorker(service_id)
            });
            record_response(ctx, service_id).await
        }
        C::Configure {
            service_id,
            display_name,
            client_id,
            api_key,
        } => {
            let _token_guard = if client_id.is_some() {
                Some(token_lock(ctx, service_id).lock_owned().await)
            } else {
                None
            };
            let blob = match &api_key {
                Some(k) => Some(protect_key(k)?),
                None => None,
            };
            drop(api_key);
            // A rename alone does not restart the worker (review finding 2).
            let restart = blob.is_some() || client_id.is_some();
            let now = ctx.now();
            let row = db(&ctx.writer, move |c| {
                store::configure(
                    c,
                    service_id,
                    &store::Configure {
                        display_name: display_name.as_deref(),
                        client_id: client_id.as_deref(),
                        protected_key: blob.as_deref(),
                    },
                    now,
                )
            })
            .await
            .map_err(storage_error)?;
            if row.enabled && restart {
                let _ = ctx.tx.send(Msg::Restart(service_id));
            }
            record_response(ctx, service_id).await
        }
        C::SignInStart { service_id } => sign_in_start(ctx, service_id).await?,
        C::SignInPoll {
            service_id,
            sign_in_id,
        } => {
            let now = ctx.now();
            let (state, message) = {
                let mut map = ctx
                    .state
                    .sign_ins
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                match map.get_mut(&sign_in_id) {
                    Some(s) if s.service_id == service_id => {
                        if s.state == SpotifySignInState::Waiting && s.expires_ms <= now {
                            s.state = SpotifySignInState::Expired;
                            s.message = Some("the sign-in expired; start again".into());
                        }
                        (s.state, s.message.clone())
                    }
                    _ => (
                        SpotifySignInState::Expired,
                        Some("unknown sign-in; start again".into()),
                    ),
                }
            };
            let service = if state == SpotifySignInState::Granted {
                record_of(ctx, service_id).await.ok()
            } else {
                None
            };
            Response::SpotifySignInStatus(Box::new(SpotifySignInStatus {
                state,
                message,
                service,
            }))
        }
        C::Test { service_id } => Response::MusicServiceTest(test(ctx, service_id).await?),
        C::SyncNow { service_id } => {
            let row = service(ctx, service_id).await?;
            if !row.has_secret {
                return Err(Response::error(
                    ErrorCode::Conflict,
                    match row.kind {
                        MusicServiceKind::Spotify => "sign in to Spotify first",
                        MusicServiceKind::Lastfm => "enter the Last.fm API key first",
                    },
                ));
            }
            if !row.enabled {
                return Err(Response::error(
                    ErrorCode::Conflict,
                    "this account is switched off",
                ));
            }
            let live = ctx.state.get(service_id);
            let throttled = live
                .last_sync_now
                .is_some_and(|t| t.elapsed() < SYNC_NOW_MIN);
            if !throttled && !live.syncing {
                ctx.state
                    .update(service_id, |l| l.last_sync_now = Some(Instant::now()));
                let before = live.generation;
                if !ctx.wake(service_id) {
                    let _ = ctx.tx.send(Msg::Restart(service_id));
                }
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline && ctx.state.get(service_id).generation == before {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            record_response(ctx, service_id).await
        }
        C::Status { service_id } => record_response(ctx, service_id).await,
    })
}

async fn test(ctx: &Arc<Ctx>, id: i64) -> Result<MusicServiceTest, Response> {
    let (row, blob) = db(&ctx.writer, move |c| {
        Ok((store::get_service(c, id)?, store::load_secret(c, id)?))
    })
    .await
    .map_err(storage_error)?;
    let row = row.ok_or_else(|| {
        Response::error(
            ErrorCode::NotFound,
            format!("music service {id} does not exist"),
        )
    })?;
    let failed = |e: String| MusicServiceTest {
        ok: false,
        account_name: None,
        error: Some(e),
    };
    let Some(blob) = blob else {
        return Ok(failed(match row.kind {
            MusicServiceKind::Spotify => "sign in to Spotify first".into(),
            MusicServiceKind::Lastfm => "enter the Last.fm API key first".into(),
        }));
    };
    let secret = secret::unprotect(&blob).map_err(|e| Response::error(ErrorCode::Internal, e))?;
    Ok(match row.kind {
        MusicServiceKind::Spotify => {
            let Ok(api) = ctx.api.as_ref() else {
                return Ok(failed("Spotify address is not valid".into()));
            };
            let result = async {
                let tokens = spotify_tokens(ctx, &row, None).await?;
                spotify::me(api, &tokens.access).await
            }
            .await;
            match result {
                Ok((_, name)) => MusicServiceTest {
                    ok: true,
                    account_name: name,
                    error: None,
                },
                Err(e) => failed(e.to_string()),
            }
        }
        MusicServiceKind::Lastfm => {
            let Ok(base) = ctx.lastfm.as_ref() else {
                return Ok(failed("Last.fm address is not valid".into()));
            };
            let pending = lastfm::PendingCache::default();
            let client = lastfm::Client {
                base,
                key: &secret,
                throttle: &ctx.throttle,
                cache: &ctx.cache,
                pending: &pending,
            };
            let user = row.username.clone().unwrap_or_default();
            match lastfm::recent_tracks(&client, &user, 1, None, None, 1, false).await {
                Ok(_) => MusicServiceTest {
                    ok: true,
                    account_name: row.username.clone(),
                    error: None,
                },
                Err(e) => failed(e.to_string()),
            }
        }
    })
}

// ---------------------------------------------------------------- Spotify sign-in

async fn cancel_sign_ins(ctx: &Ctx, service_id: i64) {
    let mut tasks = Vec::new();
    {
        let mut map = ctx
            .state
            .sign_ins
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        map.retain(|_, s| {
            if s.service_id != service_id {
                return true;
            }
            if let Some(task) = s.task.take() {
                task.abort();
                tasks.push(task);
            }
            false
        });
    }
    for task in tasks {
        let _ = task.await;
    }
}

fn set_sign_in(ctx: &Ctx, sign_in_id: i64, state: SpotifySignInState, message: Option<String>) {
    if let Some(s) = ctx
        .state
        .sign_ins
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(&sign_in_id)
    {
        s.state = state;
        s.message = message;
        s.task = None;
    }
}

async fn sign_in_start(ctx: &Arc<Ctx>, service_id: i64) -> Result<Response, Response> {
    let row = service(ctx, service_id).await?;
    if row.kind != MusicServiceKind::Spotify {
        return Err(bad("only Spotify accounts sign in in the browser"));
    }
    let client_id = row.client_id.clone().unwrap_or_default();
    let pkce = spotify::new_pkce().map_err(|e| Response::error(ErrorCode::Internal, e))?;
    let state = spotify::new_state().map_err(|e| Response::error(ErrorCode::Internal, e))?;
    cancel_sign_ins(ctx, service_id).await;
    let callback_port = ctx.config.spotify_callback_port;
    let (listener, port) = spotify::bind_callback(callback_port).map_err(|e| {
        tracing::warn!(error = %e, "could not open the sign-in listener");
        Response::error(
            ErrorCode::Conflict,
            format!("Could not open 127.0.0.1:{callback_port} for Spotify sign-in. Finish any other Spotify sign-in or wait for it to expire. If another program uses the port, close it and try again."),
        )
    })?;
    let redirect = spotify::redirect_uri(port);
    let auth_url = spotify::authorize_url(
        &ctx.config.spotify_accounts,
        &client_id,
        &redirect,
        &pkce.challenge,
        &state,
    );
    let now = ctx.now();
    let expires_ms = now + ctx.config.sign_in_timeout.as_millis() as i64;
    let sign_in_id = ctx.state.next_sign_in.fetch_add(1, Ordering::Relaxed) + 1;
    {
        let mut map = ctx
            .state
            .sign_ins
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Finished sign-ins are kept a little for late polls.
        map.retain(|_, s| s.expires_ms + 120_000 > now);
        map.insert(
            sign_in_id,
            SignIn {
                service_id,
                state: SpotifySignInState::Waiting,
                message: None,
                expires_ms,
                task: None,
            },
        );
    }
    let task_ctx = ctx.clone();
    let redirect_task = redirect.clone();
    let task = tokio::spawn(async move {
        let ctx = task_ctx;
        let outcome =
            spotify::serve_callback(listener, port, state, ctx.config.sign_in_timeout).await;
        let (st, message) = match outcome {
            None => (
                SpotifySignInState::Expired,
                Some("no answer from the browser in time; start again".into()),
            ),
            Some(spotify::CallbackOutcome::Denied(e)) => (
                SpotifySignInState::Denied,
                Some(if e == "access_denied" {
                    "access was not granted on Spotify's page".into()
                } else {
                    format!("Spotify reported: {e}")
                }),
            ),
            Some(spotify::CallbackOutcome::Code(code)) => {
                match finish_sign_in(
                    &ctx,
                    service_id,
                    &client_id,
                    &code,
                    &redirect_task,
                    &pkce.verifier,
                )
                .await
                {
                    Ok(()) => (SpotifySignInState::Granted, None),
                    Err(m) => (SpotifySignInState::Failed, Some(m)),
                }
            }
        };
        tracing::info!(service_id, state = ?st, "Spotify sign-in finished");
        set_sign_in(&ctx, sign_in_id, st, message);
    });
    if let Some(s) = ctx
        .state
        .sign_ins
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(&sign_in_id)
    {
        if s.state == SpotifySignInState::Waiting {
            s.task = Some(task);
        }
    }
    Ok(Response::SpotifySignIn(SpotifySignIn {
        service_id,
        sign_in_id,
        auth_url,
        redirect_uri: redirect,
        expires_utc_ms: expires_ms,
    }))
}

async fn finish_sign_in(
    ctx: &Ctx,
    service_id: i64,
    client_id: &str,
    code: &SecretString,
    redirect: &str,
    verifier: &SecretString,
) -> Result<(), String> {
    let accounts = ctx.accounts.as_ref().map_err(|e| e.to_string())?;
    let api = ctx.api.as_ref().map_err(|e| e.to_string())?;
    let tokens = spotify::exchange_code(accounts, client_id, code, redirect, verifier, ctx.now())
        .await
        .map_err(|e| e.to_string())?;
    let (account, name) = spotify::me(api, &tokens.access)
        .await
        .map_err(|e| e.to_string())?;
    let fingerprint = spotify::account_fingerprint(&account);
    let secret = tokens.to_secret();
    drop(tokens);
    let blob = secret::protect(&secret)?;
    drop(secret);
    // Under the account's token lock: a refresh still in flight for the old
    // sign-in finishes first and cannot overwrite these tokens (review nit 2).
    let lock = token_lock(ctx, service_id);
    let _held = lock.lock().await;
    let now = ctx.now();
    let client_id = client_id.to_owned();
    db(&ctx.writer, move |c| {
        store::set_signed_in(
            c,
            service_id,
            &client_id,
            &fingerprint,
            name.as_deref(),
            &blob,
            now,
        )
    })
    .await
    .map_err(|e| match e {
        StorageError::Conflict(m) | StorageError::NotFound(m) => m,
        other => other.to_string(),
    })?;
    tracing::info!(service_id, "signed in to Spotify");
    let _ = ctx.tx.send(Msg::Restart(service_id));
    Ok(())
}

#[cfg(test)]
mod tests;
