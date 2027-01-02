//! File imports (Feature 8a, ADR 0007): Spotify streaming history and
//! YouTube watch history from a file the user picked in the dashboard.
//!
//! * One import at a time, on its own thread (`2logit-import`, exists only
//!   while an import runs). The IPC thread only queues work.
//! * Two passes over the file: **check** (decode everything, count, find the
//!   format and the time window; nothing written, so a broken or hostile
//!   file is refused before any change) and **write** (decode again, write
//!   batches of [`Limits::batch`] plays through the single database writer,
//!   one short transaction each, so live tracking is never held up), then
//!   the mirror step (`twologit_storage::file_imports::finish_import`).
//! * Memory stays flat: entries are decoded one at a time into typed structs
//!   (`json`), only the current batch is held; ZIP entries are inflated
//!   while reading (`zip`), never extracted.
//! * Cancellation (`cancel_import`, engine shutdown) is checked on every
//!   read and between batches. Shutdown stops this first, before the
//!   providers, the reader and the writer.
//! * Privacy: the path and file name are never stored or logged; messages
//!   never contain them; only allow-listed facts of each entry are decoded.

pub mod input;
pub mod json;
pub mod letterboxd;
pub mod lists;
pub mod parse;
pub mod zip;

use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::Connection;
use tokio::sync::oneshot;
use twologit_core::query::{
    ImportCounts, ImportHint, ImportKind, ImportPhase, ImportProgress, ImportRecord, ImportState,
};
use twologit_core::secret::SecretString;
use twologit_core::{TzOffsetMin, UtcMillis};
use twologit_ipc::{ErrorCode, ImportCommand, QueryFuture, Response};
use twologit_storage::file_imports::{self as store, PlayItem, ViewItem};
use twologit_storage::{Clock, Error as StorageError, WriterClient};

use self::input::{Ext, FileLimits, Opened};
use self::json::{Guard, JsonStop, for_each_element, sniff};
use self::parse::{Play, RawEntry, Skip, View};

/// Plays deleted per writer transaction when an import is removed.
const REMOVE_CHUNK: u32 = 5000;

/// JSON files of one YouTube folder that are checked for watches (the history
/// folder has two or three).
const MAX_JSON_PER_FOLDER: usize = 5;
/// YouTube folders looked at for that.
const MAX_FOLDERS: usize = 1000;
/// How much of such a file is read at most. The answer to the request waits
/// for it.
const MAX_LOOK: u64 = 4 << 20;

/// Caps and batch size of the import (tests use small ones).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub file: FileLimits,
    pub zip: zip::Limits,
    /// Plays / views per writer transaction.
    pub batch: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            file: FileLimits::default(),
            zip: zip::Limits::default(),
            batch: 2000,
        }
    }
}

/// The file-import service (cloneable handle).
#[derive(Clone)]
pub struct Imports {
    inner: Arc<Inner>,
}

struct Inner {
    writer: WriterClient,
    clock: Arc<dyn Clock>,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
    limits: Limits,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    stopped: bool,
}

struct Running {
    /// Set once the import row exists.
    id: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    /// The engine is stopping (message differs from a user cancel).
    shutdown: Arc<AtomicBool>,
    progress: Arc<Progress>,
    finished: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Progress {
    phase: AtomicU8,
    done: Arc<AtomicU64>,
    total: AtomicU64,
    entries: Arc<AtomicU64>,
}

impl Progress {
    fn snapshot(&self) -> ImportProgress {
        ImportProgress {
            phase: match self.phase.load(Ordering::Relaxed) {
                0 => ImportPhase::Checking,
                1 => ImportPhase::Writing,
                _ => ImportPhase::Finishing,
            },
            bytes_done: self.done.load(Ordering::Relaxed),
            bytes_total: self.total.load(Ordering::Relaxed),
            entries_done: self.entries.load(Ordering::Relaxed),
        }
    }

    fn start_phase(&self, phase: u8) {
        self.phase.store(phase, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
        self.entries.store(0, Ordering::Relaxed);
    }
}

fn error_response(e: &StorageError) -> Response {
    match e {
        StorageError::NotFound(m) => Response::error(ErrorCode::NotFound, m.clone()),
        StorageError::Conflict(m) => Response::error(ErrorCode::Conflict, m.clone()),
        StorageError::Invalid(v) => Response::error(ErrorCode::BadRequest, v.to_string()),
        StorageError::WriterStopped => unavailable(),
        other => {
            tracing::error!(error = %other, "an import request failed");
            Response::error(
                ErrorCode::Internal,
                "the request failed; see the engine log",
            )
        }
    }
}

fn unavailable() -> Response {
    Response::error(
        ErrorCode::Unavailable,
        "the engine is not accepting imports right now",
    )
}

/// Run `job` on the writer and wait for it (import thread only, never the
/// writer thread).
fn writer_call<R: Send + 'static>(
    writer: &WriterClient,
    job: impl FnOnce(&mut Connection) -> twologit_storage::Result<R> + Send + 'static,
) -> twologit_storage::Result<R> {
    let (tx, rx) = mpsc::channel();
    writer.exec(move |conn| {
        let _ = tx.send(job(conn));
    })?;
    rx.recv().map_err(|_| StorageError::WriterStopped)?
}

impl Imports {
    pub fn new(
        writer: WriterClient,
        clock: Arc<dyn Clock>,
        tz_at: fn(UtcMillis) -> TzOffsetMin,
        limits: Limits,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                writer,
                clock,
                tz_at,
                limits,
                state: Mutex::new(State::default()),
            }),
        }
    }

    pub fn request(&self, command: ImportCommand) -> QueryFuture {
        match command {
            ImportCommand::Start { path, kind } => self.start(path, kind),
            ImportCommand::Status { id } => self.status(id),
            ImportCommand::List => self.list(),
            ImportCommand::Cancel { id } => self.cancel(id),
            ImportCommand::Remove { id } => self.remove(id),
            ImportCommand::AcceptChanges { id } => self.accept(id),
        }
    }

    /// Cancel a running import and wait for its thread (engine shutdown,
    /// before the writer stops). Later requests answer `unavailable`.
    pub fn stop(&self) {
        let running = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.stopped = true;
            state.running.take()
        };
        if let Some(mut running) = running {
            let was_running = !running.finished.load(Ordering::SeqCst);
            running.shutdown.store(true, Ordering::SeqCst);
            running.cancel.store(true, Ordering::SeqCst);
            if let Some(thread) = running.thread.take() {
                if thread.join().is_err() {
                    tracing::error!("the import thread panicked");
                }
            }
            if was_running {
                tracing::info!("import stopped for shutdown");
            }
        }
    }

    /// The live progress of import `id`, if it is the one running.
    fn progress_of(&self, id: i64) -> Option<ImportProgress> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state
            .running
            .as_ref()
            .filter(|r| {
                id > 0
                    && !r.finished.load(Ordering::SeqCst)
                    && r.id.load(Ordering::SeqCst) == id as u64
            })
            .map(|r| r.progress.snapshot())
    }

    fn db<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection) -> twologit_storage::Result<R> + Send + 'static,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<R, Response>> + Send>> {
        let (tx, rx) = oneshot::channel();
        let queued = self.inner.writer.exec(move |conn| {
            let _ = tx.send(job(conn));
        });
        Box::pin(async move {
            if queued.is_err() {
                return Err(unavailable());
            }
            match rx.await {
                Ok(Ok(r)) => Ok(r),
                Ok(Err(e)) => Err(error_response(&e)),
                Err(_) => Err(unavailable()),
            }
        })
    }

    fn with_progress(&self, mut rec: ImportRecord) -> ImportRecord {
        if rec.state == ImportState::Running {
            rec.progress = self.progress_of(rec.id);
        }
        rec
    }

    fn status(&self, id: i64) -> QueryFuture {
        let me = self.clone();
        let fut = self.db(move |c| store::get_import(c, id));
        Box::pin(async move {
            match fut.await {
                Ok(Some(rec)) => Response::Import(Box::new(me.with_progress(rec))),
                Ok(None) => {
                    Response::error(ErrorCode::NotFound, format!("import {id} does not exist"))
                }
                Err(r) => r,
            }
        })
    }

    fn list(&self) -> QueryFuture {
        let me = self.clone();
        let fut = self.db(|c| store::list_imports(c));
        Box::pin(async move {
            match fut.await {
                Ok(items) => Response::Imports {
                    items: items.into_iter().map(|r| me.with_progress(r)).collect(),
                },
                Err(r) => r,
            }
        })
    }

    fn remove(&self, id: i64) -> QueryFuture {
        let now = self.inner.clock.now_ms();
        let me = self.clone();
        Box::pin(async move {
            // Large imports are deleted in short steps (other writes run in
            // between), then the rest in one transaction.
            let mut chunked = 0;
            loop {
                match me
                    .db(move |c| store::remove_import_chunk(c, id, REMOVE_CHUNK, now))
                    .await
                {
                    Ok((n, more)) => {
                        chunked += n;
                        if !more {
                            break;
                        }
                    }
                    Err(r) => return r,
                }
            }
            let fut = me.db(move |c| {
                let removed = store::remove_import(c, id, now)?;
                Ok((removed, store::list_imports(c)?))
            });
            match fut.await {
                Ok((mut removed, items)) => {
                    removed.deleted += chunked;
                    tracing::info!(
                        import = id,
                        deleted = removed.deleted,
                        shown_again = removed.shown_again,
                        "import removed"
                    );
                    Response::Imports { items }
                }
                Err(r) => r,
            }
        })
    }

    fn accept(&self, id: i64) -> QueryFuture {
        let now = self.inner.clock.now_ms();
        let me = self.clone();
        Box::pin(async move {
            // In steps of REMOVE_CHUNK plays (other writes run in between).
            // If the IPC timeout ends this request first, the steps done
            // stay: the record is still `guard` with a smaller
            // `pending_hide`, and the same request continues.
            let last = loop {
                match me
                    .db(move |c| store::accept_changes_chunk(c, id, REMOVE_CHUNK, now))
                    .await
                {
                    Ok((_, true)) => {}
                    Ok((rec, false)) => break Ok(rec),
                    Err(r) => break Err(r),
                }
            };
            match last {
                Ok(rec) => {
                    tracing::info!(
                        import = id,
                        hidden = rec.counts.hidden,
                        "import changes accepted"
                    );
                    Response::Import(Box::new(rec))
                }
                Err(r) => r,
            }
        })
    }

    fn cancel(&self, id: i64) -> QueryFuture {
        let finished = {
            let state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state
                .running
                .as_ref()
                .filter(|r| {
                    id > 0
                        && !r.finished.load(Ordering::SeqCst)
                        && r.id.load(Ordering::SeqCst) == id as u64
                })
                .map(|r| {
                    r.cancel.store(true, Ordering::SeqCst);
                    r.finished.clone()
                })
        };
        let Some(finished) = finished else {
            return Box::pin(async move {
                Response::error(ErrorCode::Conflict, format!("import {id} is not running"))
            });
        };
        let me = self.clone();
        Box::pin(async move {
            // The current batch finishes first (well under a second).
            for _ in 0..100 {
                if finished.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            me.status(id).await
        })
    }

    fn start(&self, path: SecretString, hint: ImportHint) -> QueryFuture {
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.stopped {
                return Box::pin(async { unavailable() });
            }
            if let Some(r) = &mut state.running {
                if !r.finished.load(Ordering::SeqCst) {
                    return Box::pin(async {
                        Response::error(ErrorCode::Conflict, "another import is still running")
                    });
                }
                if let Some(thread) = r.thread.take() {
                    let _ = thread.join();
                }
            }
            let running = Running {
                // 0 = no row yet (database ids start at 1).
                id: Arc::new(AtomicU64::new(0)),
                cancel: Arc::new(AtomicBool::new(false)),
                shutdown: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(Progress::default()),
                finished: Arc::new(AtomicBool::new(false)),
                thread: None,
            };
            let job = Job {
                inner: self.inner.clone(),
                id: running.id.clone(),
                cancel: running.cancel.clone(),
                shutdown: running.shutdown.clone(),
                progress: running.progress.clone(),
                finished: running.finished.clone(),
            };
            let spawned = std::thread::Builder::new()
                .name("2logit-import".into())
                .spawn(move || job.run(path, hint, tx));
            match spawned {
                Ok(thread) => {
                    state.running = Some(Running {
                        thread: Some(thread),
                        ..running
                    });
                }
                Err(_) => {
                    return Box::pin(async {
                        Response::error(ErrorCode::Internal, "could not start the import")
                    });
                }
            }
        }
        Box::pin(async move { rx.await.unwrap_or_else(|_| unavailable()) })
    }
}

/// One import on its thread.
struct Job {
    inner: Arc<Inner>,
    id: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    progress: Arc<Progress>,
    finished: Arc<AtomicBool>,
}

/// Why an import ended early.
struct Failure {
    state: ImportState,
    message: String,
}

impl Failure {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            state: ImportState::Failed,
            message: message.into(),
        }
    }
}

/// What a selected source is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Extended {
        video: bool,
    },
    Account,
    Youtube,
    /// A single JSON file whose name says nothing: decided by its content.
    Unknown,
}

impl Role {
    fn kind(self) -> Option<ImportKind> {
        match self {
            Role::Extended { .. } => Some(ImportKind::SpotifyExtended),
            Role::Account => Some(ImportKind::SpotifyAccount),
            Role::Youtube => Some(ImportKind::Youtube),
            Role::Unknown => None,
        }
    }
}

/// The role of a ZIP entry or JSON file by its name (`None`: not a history
/// file). `path_lower` is the whole lowercase entry name.
fn role_of(path_lower: &str) -> Option<Role> {
    let name = path_lower.rsplit(['/', '\\']).next().unwrap_or(path_lower);
    if !name.ends_with(".json") {
        return None;
    }
    if name.starts_with("streaming_history_video_") {
        Some(Role::Extended { video: true })
    } else if name.starts_with("streaming_history_audio_") || name.starts_with("endsong_") {
        Some(Role::Extended { video: false })
    } else if name.starts_with("streaminghistory") {
        Some(Role::Account)
    } else if path_lower.contains("youtube") && !name.starts_with("search-history") {
        Some(Role::Youtube)
    } else {
        None
    }
}

/// What the check pass found.
#[derive(Debug, Default)]
struct Scan {
    kind: Option<ImportKind>,
    counts: ImportCounts,
    window: Option<(UtcMillis, UtcMillis)>,
    items: u64,
}

enum Item {
    Play(Play),
    View(View),
}

/// The selected sources of the file.
enum Sources {
    Json(File, Role, u64),
    Zip(File, Vec<(zip::Entry, Role)>),
}

impl Sources {
    fn total_bytes(&self) -> u64 {
        match self {
            Sources::Json(_, _, len) => *len,
            Sources::Zip(_, entries) => entries.iter().map(|(e, _)| e.size).sum(),
        }
    }
}

/// Why a file is refused before an import exists: `NotFound` when it is
/// fine but has no history in it (another part of a split export may),
/// `BadRequest` for everything else.
type Refusal = (ErrorCode, String);

fn bad(message: impl Into<String>) -> Refusal {
    (ErrorCode::BadRequest, message.into())
}

fn hint_allows(hint: ImportHint, kind: ImportKind) -> bool {
    match hint {
        ImportHint::Auto => true,
        ImportHint::Spotify => kind != ImportKind::Youtube,
        ImportHint::Youtube => kind == ImportKind::Youtube,
    }
}

fn wrong_service(hint: ImportHint) -> String {
    match hint {
        ImportHint::Youtube => "this is not a YouTube watch history".into(),
        _ => "this is not a Spotify streaming history".into(),
    }
}

impl Job {
    fn run(self, path: SecretString, hint: ImportHint, reply: oneshot::Sender<Response>) {
        let opened = input::open(path.expose(), &self.inner.limits.file);
        drop(path);
        let sources = match opened
            .map_err(bad)
            .and_then(|o| select_sources(o, hint, &self.inner.limits))
            .and_then(|mut s| precheck(&mut s).map(|()| s).map_err(bad))
        {
            Ok(s) => s,
            // `finished` is set before replying, so a request sent right
            // after this answer never sees a stale "running" import.
            Err((code, message)) => {
                self.finished.store(true, Ordering::SeqCst);
                let _ = reply.send(Response::error(code, message));
                return;
            }
        };
        let now = self.inner.clock.now_ms();
        let created = writer_call(&self.inner.writer, move |c| {
            let id = store::create_import(c, now)?;
            store::get_import(c, id)
        });
        let rec = match created {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                self.finished.store(true, Ordering::SeqCst);
                let _ = reply.send(Response::error(ErrorCode::Internal, "the import was lost"));
                return;
            }
            Err(e) => {
                self.finished.store(true, Ordering::SeqCst);
                let _ = reply.send(error_response(&e));
                return;
            }
        };
        let id = rec.id;
        self.id.store(id as u64, Ordering::SeqCst);
        self.progress
            .total
            .store(sources.total_bytes(), Ordering::Relaxed);
        let mut rec = rec;
        rec.progress = Some(self.progress.snapshot());
        let _ = reply.send(Response::Import(Box::new(rec)));
        tracing::info!(import = id, "import started");
        let mut counts = ImportCounts::default();
        let result = self.import(id, sources, hint, &mut counts);
        match result {
            Ok(rec) => tracing::info!(
                import = id,
                kind = rec.kind.map(ImportKind::as_str),
                state = rec.state.as_str(),
                entries = rec.counts.entries,
                inserted = rec.counts.inserted,
                already_present = rec.counts.already_present,
                skipped_live = rec.counts.skipped_live,
                hidden = rec.counts.hidden,
                pending_hide = rec.counts.pending_hide,
                "import finished"
            ),
            Err(failure) => {
                let (state, message) = if self.shutdown.load(Ordering::SeqCst) {
                    (
                        ImportState::Cancelled,
                        "The engine stopped during this import. Plays written so far were kept; \
                         import the file again to complete it, or remove this import."
                            .to_owned(),
                    )
                } else {
                    (failure.state, failure.message)
                };
                let now = self.inner.clock.now_ms();
                let c = counts;
                let msg = message.clone();
                let finished = self.finished.clone();
                if let Err(e) = writer_call(&self.inner.writer, move |conn| {
                    store::end_import(conn, id, state, &msg, &c, now)?;
                    finished.store(true, Ordering::SeqCst);
                    Ok(())
                }) {
                    tracing::error!(import = id, error = %e, "could not record the end of an import");
                }
                tracing::info!(import = id, state = state.as_str(), "import ended early");
            }
        }
        self.finished.store(true, Ordering::SeqCst);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn import(
        &self,
        id: i64,
        mut sources: Sources,
        hint: ImportHint,
        counts: &mut ImportCounts,
    ) -> Result<ImportRecord, Failure> {
        let now = self.inner.clock.now_ms();
        // Pass 1: check.
        self.progress.start_phase(0);
        let mut scan = Scan::default();
        self.walk(
            &mut sources,
            hint,
            &mut scan.kind,
            |entry| {
                match entry {
                    Ok(Item::Play(p)) => {
                        scan.items += 1;
                        extend(&mut scan.window, p.start_ms, p.end_ms);
                    }
                    Ok(Item::View(v)) => {
                        scan.items += 1;
                        extend(&mut scan.window, v.viewed_ms, v.viewed_ms);
                    }
                    Err(skip) => count_skip(&mut scan.counts, skip),
                }
                scan.counts.entries += 1;
                Ok(())
            },
            now,
        )?;
        let Some(kind) = scan.kind else {
            return Err(Failure::failed(
                "no Spotify plays or YouTube views were found in this file",
            ));
        };
        let Some(window) = scan.window else {
            return Err(Failure::failed(format!(
                "nothing to import: {} entries, {} shorter than 30 s, {} private, {} ads, {} \
                 removed, {} other",
                scan.counts.entries,
                scan.counts.skipped_short,
                scan.counts.skipped_private,
                scan.counts.skipped_ads,
                scan.counts.skipped_removed,
                scan.counts.skipped_other
            )));
        };
        let writer = &self.inner.writer;
        // Only a complete export (a ZIP: every history file of its kind is
        // read) may hide earlier plays; a single JSON file only adds.
        let mirror = matches!(sources, Sources::Zip(..));
        let newest = writer_call(writer, move |c| {
            store::set_kind_and_window(c, id, kind, window, mirror)?;
            store::is_newest(c, id, kind, window.1)
        })
        .map_err(|e| Failure::failed(format!("could not prepare the import: {e}")))?;
        *counts = ImportCounts {
            entries: scan.counts.entries,
            skipped_short: scan.counts.skipped_short,
            skipped_private: scan.counts.skipped_private,
            skipped_ads: scan.counts.skipped_ads,
            skipped_removed: scan.counts.skipped_removed,
            skipped_other: scan.counts.skipped_other,
            ..ImportCounts::default()
        };
        // Pass 2: write.
        self.progress.start_phase(1);
        let batch = self.inner.limits.batch.max(1);
        let mut plays: Vec<PlayItem> = Vec::with_capacity(batch);
        let mut views: Vec<ViewItem> = Vec::with_capacity(batch);
        let mut tz = TzCache::new(self.inner.tz_at);
        let mut written = ImportCounts::default();
        let mut write_error: Option<Failure> = None;
        // Subject ids of earlier batches (moved into each writer job).
        let cache: std::cell::Cell<Option<store::SubjectCache>> = std::cell::Cell::new(None);
        let flush_plays = |plays: &mut Vec<PlayItem>, written: &mut ImportCounts| {
            if plays.is_empty() {
                return Ok(());
            }
            if self.cancelled() {
                return Err("cancelled".to_owned());
            }
            let items = std::mem::take(plays);
            let now = self.inner.clock.now_ms();
            let mut subjects = cache.take().unwrap_or_default();
            let (r, subjects) = writer_call(writer, move |c| {
                let r = store::apply_play_batch(c, id, kind, newest, &items, &mut subjects, now)?;
                Ok((r, subjects))
            })
            .map_err(|e| format!("writing failed: {e}"))?;
            cache.set(Some(subjects));
            add_batch(written, r);
            plays.reserve(batch);
            Ok(())
        };
        let flush_views = |views: &mut Vec<ViewItem>, written: &mut ImportCounts| {
            if views.is_empty() {
                return Ok(());
            }
            if self.cancelled() {
                return Err("cancelled".to_owned());
            }
            let items = std::mem::take(views);
            let now = self.inner.clock.now_ms();
            let mut subjects = cache.take().unwrap_or_default();
            let (r, subjects) = writer_call(writer, move |c| {
                let r = store::apply_view_batch(c, id, newest, &items, &mut subjects, now)?;
                Ok((r, subjects))
            })
            .map_err(|e| format!("writing failed: {e}"))?;
            cache.set(Some(subjects));
            add_batch(written, r);
            views.reserve(batch);
            Ok(())
        };
        let mut expected = Some(kind);
        let walked = self.walk(
            &mut sources,
            hint,
            &mut expected,
            |entry| {
                match entry {
                    Ok(Item::Play(p)) => {
                        plays.push(PlayItem {
                            external_id: p.external_id,
                            start_tz_offset_min: tz.at(p.start_ms),
                            end_tz_offset_min: tz.at(p.end_ms),
                            subject: p.item.subject,
                            start_ms: p.start_ms,
                            end_ms: p.end_ms,
                            tracking: p.tracking,
                            confidence: p.confidence,
                            metadata: (!p.item.metadata.is_empty()).then_some(p.item.metadata),
                        });
                        if plays.len() >= batch {
                            flush_plays(&mut plays, &mut written)?;
                        }
                    }
                    Ok(Item::View(v)) => {
                        views.push(ViewItem {
                            external_id: v.external_id,
                            tz_offset_min: tz.at(v.viewed_ms),
                            subject: v.item.subject,
                            viewed_ms: v.viewed_ms,
                            channel: v.channel,
                        });
                        if views.len() >= batch {
                            flush_views(&mut views, &mut written)?;
                        }
                    }
                    Err(_) => {}
                }
                Ok(())
            },
            now,
        );
        if let Err(f) = walked {
            write_error = Some(f);
        }
        if write_error.is_none() {
            if let Err(m) = flush_plays(&mut plays, &mut written)
                .and_then(|()| flush_views(&mut views, &mut written))
            {
                write_error = Some(self.stop_reason(m));
            }
        }
        counts.inserted = written.inserted;
        counts.already_present = written.already_present;
        counts.skipped_live = written.skipped_live;
        counts.skipped_other += written.skipped_other;
        counts.unhidden = written.unhidden;
        counts.replaced_lastfm = written.replaced_lastfm;
        counts.imported = counts.inserted + counts.already_present;
        if let Some(f) = write_error {
            return Err(f);
        }
        if self.cancelled() {
            return Err(self.stop_reason("cancelled".into()));
        }
        // Mirror step.
        self.progress.start_phase(2);
        let c = *counts;
        let now = self.inner.clock.now_ms();
        // `finished` is set inside the writer job, so a status read right
        // after the commit and a new import never see a stale "running".
        let finished = self.finished.clone();
        writer_call(writer, move |conn| {
            let rec = store::finish_import(conn, id, c, now)?;
            finished.store(true, Ordering::SeqCst);
            Ok(rec)
        })
        .map_err(|e| Failure::failed(format!("finishing failed: {e}")))
    }

    fn stop_reason(&self, message: String) -> Failure {
        if self.cancelled() {
            Failure {
                state: ImportState::Cancelled,
                message: "Cancelled. Plays written so far were kept; import the file again to \
                          complete it, or remove this import."
                    .into(),
            }
        } else {
            Failure::failed(message)
        }
    }

    /// Decode every selected source, calling `f` with each entry's result.
    /// `expected` fixes the kind (pass 2) or is set by the first recognised
    /// entry (pass 1); entries of another kind are skipped as `Other`.
    fn walk(
        &self,
        sources: &mut Sources,
        hint: ImportHint,
        expected: &mut Option<ImportKind>,
        mut f: impl FnMut(Result<Item, Skip>) -> Result<(), String>,
        now: UtcMillis,
    ) -> Result<(), Failure> {
        let entries = self.progress.entries.clone();
        let mut one = |reader: &mut dyn Read, role: Role| -> Result<(), Failure> {
            let guarded = Guard::new(
                reader,
                self.inner
                    .limits
                    .zip
                    .max_entry
                    .max(self.inner.limits.file.max_json),
                self.progress.done.clone(),
                self.cancel.clone(),
            );
            let sniffed = sniff(guarded).map_err(|e| match e {
                json::SniffError::Stopped(json::GuardStop::Cancelled) => {
                    self.stop_reason("cancelled".into())
                }
                other => Failure::failed(other.to_string()),
            })?;
            // serde_json reads byte by byte: buffer above the guard, so the
            // guard (and the inflater below it) see large reads.
            let buffered = std::io::BufReader::with_capacity(64 * 1024, sniffed);
            let video = matches!(role, Role::Extended { video: true });
            let mut wrong = false;
            let result = for_each_element(buffered, |raw: Option<RawEntry>| {
                entries.fetch_add(1, Ordering::Relaxed);
                let Some(raw) = raw else {
                    return f(Err(Skip::Other));
                };
                let Some(kind) = parse::entry_kind(&raw) else {
                    return f(Err(Skip::Other));
                };
                let wanted = match (*expected, role.kind()) {
                    (Some(k), _) => k,
                    (None, Some(k)) => {
                        *expected = Some(k);
                        k
                    }
                    (None, None) => {
                        if !hint_allows(hint, kind) {
                            wrong = true;
                            return Err(wrong_service(hint));
                        }
                        *expected = Some(kind);
                        kind
                    }
                };
                if kind != wanted {
                    return f(Err(Skip::Other));
                }
                let item = match kind {
                    ImportKind::SpotifyExtended => {
                        parse::spotify_extended(&raw, video, now).map(Item::Play)
                    }
                    ImportKind::SpotifyAccount => parse::spotify_account(&raw, now).map(Item::Play),
                    ImportKind::Youtube => parse::youtube(&raw, now).map(Item::View),
                };
                f(item)
            });
            match result {
                Ok(_) => Ok(()),
                Err(JsonStop::Guard(json::GuardStop::Cancelled)) => {
                    Err(self.stop_reason("cancelled".into()))
                }
                Err(JsonStop::Callback(m)) if wrong => Err(Failure::failed(m)),
                Err(JsonStop::Callback(m)) => Err(self.stop_reason(m)),
                Err(other) => Err(Failure::failed(other.to_string())),
            }
        };
        match sources {
            Sources::Json(file, role, _) => {
                use std::io::Seek;
                file.seek(std::io::SeekFrom::Start(0))
                    .map_err(|_| Failure::failed("could not read the file"))?;
                let mut reader = std::io::BufReader::with_capacity(64 * 1024, &*file);
                one(&mut reader, *role)
            }
            Sources::Zip(file, list) => {
                for (entry, role) in list.iter() {
                    let mut reader =
                        zip::open_entry(file, entry).map_err(|e| Failure::failed(e.to_string()))?;
                    one(&mut reader, *role)?;
                }
                Ok(())
            }
        }
    }
}

fn extend(window: &mut Option<(UtcMillis, UtcMillis)>, s: UtcMillis, e: UtcMillis) {
    *window = Some(match *window {
        Some((a, b)) => (a.min(s), b.max(e)),
        None => (s, e),
    });
}

fn count_skip(c: &mut ImportCounts, skip: Skip) {
    match skip {
        Skip::Short => c.skipped_short += 1,
        Skip::Private => c.skipped_private += 1,
        Skip::Ads => c.skipped_ads += 1,
        Skip::Removed => c.skipped_removed += 1,
        Skip::Other => c.skipped_other += 1,
    }
}

fn add_batch(c: &mut ImportCounts, b: store::BatchCounts) {
    c.inserted += b.inserted;
    c.already_present += b.already_present;
    c.skipped_live += b.skipped_live;
    c.skipped_other += b.skipped_invalid;
    c.unhidden += b.unhidden;
    c.replaced_lastfm += b.replaced_lastfm;
}

/// Historic UTC offsets, remembered per hour (entries are mostly in order).
struct TzCache {
    tz_at: fn(UtcMillis) -> TzOffsetMin,
    last: Option<(i64, TzOffsetMin)>,
}

impl TzCache {
    fn new(tz_at: fn(UtcMillis) -> TzOffsetMin) -> Self {
        Self { tz_at, last: None }
    }

    fn at(&mut self, t: UtcMillis) -> TzOffsetMin {
        let hour = t.div_euclid(3_600_000);
        if let Some((h, off)) = self.last {
            if h == hour {
                return off;
            }
        }
        let off = (self.tz_at)(hour * 3_600_000);
        self.last = Some((hour, off));
        off
    }
}

/// Look at the start of the first source (HTML, UTF-16, not a list), so
/// such files are refused before an import row exists.
fn precheck(sources: &mut Sources) -> Result<(), String> {
    use std::io::{Seek, SeekFrom};
    match sources {
        Sources::Json(file, _, _) => {
            file.seek(SeekFrom::Start(0))
                .map_err(|_| "could not read the file".to_owned())?;
            sniff(std::io::BufReader::new(&*file))
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        Sources::Zip(file, list) => {
            let Some((entry, _)) = list.first() else {
                return Ok(());
            };
            let reader = zip::open_entry(file, entry).map_err(|e| e.to_string())?;
            sniff(reader).map(|_| ()).map_err(|e| e.to_string())
        }
    }
}

fn base_name(path_lower: &str) -> &str {
    path_lower.rsplit(['/', '\\']).next().unwrap_or(path_lower)
}

/// Whether one of the first entries of a ZIP entry is a YouTube watch (a
/// `watch?v=` / `youtu.be/` link under a YouTube header).
fn looks_like_watch_history(file: &mut File, entry: &zip::Entry) -> bool {
    let Ok(reader) = zip::open_entry(file, entry) else {
        return false;
    };
    let guard = Guard::new(
        reader,
        MAX_LOOK,
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let Ok(sniffed) = sniff(guard) else {
        return false;
    };
    let mut seen = 0;
    let mut watch = false;
    let _ = for_each_element(
        std::io::BufReader::with_capacity(64 * 1024, sniffed),
        |raw: Option<RawEntry>| {
            seen += 1;
            if let Some(raw) = raw {
                let header = raw.header.0.as_deref().unwrap_or("");
                let url = raw.title_url.0.as_deref().unwrap_or("");
                if header.starts_with("YouTube")
                    && (url.contains("youtube.com/watch?") || url.contains("youtu.be/"))
                {
                    watch = true;
                }
            }
            if watch || seen >= 50 {
                return Err("enough".into());
            }
            Ok(())
        },
    );
    watch
}

/// Pick the history entries of a ZIP (or classify a JSON file).
fn select_sources(opened: Opened, hint: ImportHint, limits: &Limits) -> Result<Sources, Refusal> {
    let Opened {
        mut file,
        len,
        ext,
        name_lower,
    } = opened;
    if matches!(ext, Ext::Csv | Ext::Xml | Ext::Gz) {
        return Err(bad("choose a .zip or .json file"));
    }
    if ext == Ext::Json {
        let role = role_of(&name_lower).unwrap_or(Role::Unknown);
        if let Some(kind) = role.kind() {
            if !hint_allows(hint, kind) {
                return Err(bad(wrong_service(hint)));
            }
        }
        return Ok(Sources::Json(file, role, len));
    }
    let mut html = false;
    let allowed =
        |lower: &str| role_of(lower).filter(|r| r.kind().is_some_and(|k| hint_allows(hint, k)));
    // First the names that are certainly a history.
    let mut entries = zip::list_entries(&mut file, &limits.zip, |name| {
        let lower = name.to_lowercase();
        if lower.contains("youtube") && (lower.ends_with(".html") || lower.ends_with(".htm")) {
            html = true;
        }
        allowed(&lower)
            .is_some_and(|r| r != Role::Youtube || base_name(&lower) == "watch-history.json")
    })
    .map_err(|e| bad(e.to_string()))?;
    if entries.is_empty() && hint_allows(hint, ImportKind::Youtube) {
        // Then localised names. A folder with many JSON files is not the
        // history (older exports have one per uploaded video), so only the
        // first few of each folder are looked at.
        let mut per_folder = std::collections::HashMap::<String, usize>::new();
        let maybe = zip::Limits {
            skip_excess: true,
            ..limits.zip
        };
        entries = zip::list_entries(&mut file, &maybe, |name| {
            let lower = name.to_lowercase();
            if allowed(&lower) != Some(Role::Youtube) {
                return false;
            }
            let folder = &lower[..lower.len() - base_name(&lower).len()];
            if !per_folder.contains_key(folder) && per_folder.len() >= MAX_FOLDERS {
                return false;
            }
            let seen = per_folder.entry(folder.to_owned()).or_default();
            *seen += 1;
            *seen <= MAX_JSON_PER_FOLDER
        })
        .map_err(|e| bad(e.to_string()))?;
    }
    let mut with_roles: Vec<(zip::Entry, Role)> = entries
        .into_iter()
        .filter_map(|e| role_of(&e.name.to_lowercase()).map(|r| (e, r)))
        .collect();
    // Other JSON files of a Takeout YouTube folder (localised names) count
    // only if their entries are watches (search history and the like are
    // not).
    with_roles.retain(|(e, r)| {
        *r != Role::Youtube
            || base_name(&e.name.to_lowercase()) == "watch-history.json"
            || looks_like_watch_history(&mut file, e)
    });
    // One kind per import: the extended history if present, else account
    // data, else YouTube.
    let pick = [
        ImportKind::SpotifyExtended,
        ImportKind::SpotifyAccount,
        ImportKind::Youtube,
    ]
    .into_iter()
    .find(|k| with_roles.iter().any(|(_, r)| r.kind() == Some(*k)));
    let Some(kind) = pick else {
        if html {
            return Err(bad(
                "this Takeout archive contains the HTML version of the YouTube history; in \
                 Google Takeout choose the JSON format for the YouTube history and export again",
            ));
        }
        let message = match hint {
            ImportHint::Youtube => {
                "no YouTube watch history (watch-history.json) was found in this ZIP"
            }
            ImportHint::Spotify => "no Spotify streaming history files were found in this ZIP",
            ImportHint::Auto => {
                "no Spotify streaming history or YouTube watch history was found in this ZIP"
            }
        };
        return Err((ErrorCode::NotFound, message.into()));
    };
    let list = with_roles
        .into_iter()
        .filter(|(_, r)| r.kind() == Some(kind))
        .collect();
    Ok(Sources::Zip(file, list))
}
