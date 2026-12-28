//! The single database writer.
//!
//! One dedicated thread owns the read-write [`Database`]. Providers emit
//! [`ProviderEvent`]s through an [`EventSink`] into an unbounded channel; the
//! writer applies them in arrival order, in batches:
//!
//! * a batch is committed in one transaction when it is
//!   [`WriterConfig::flush_interval`] old or holds [`WriterConfig::max_batch`]
//!   events, on
//!   [`WriterHandle::flush`], before any command, and on shutdown;
//! * every event runs inside its own savepoint, so an invalid event (bad
//!   key, privacy rule, conflicting open span, ...) is rolled back and
//!   logged on its own and never takes the batch or the thread down;
//! * if the commit itself fails (disk full, I/O error) the batch is kept and
//!   retried, and the in-memory handle map is restored; nothing is dropped
//!   silently (see [`WriterConfig::max_pending`]).
//!
//! Idle cost: with nothing pending and no open span the thread blocks in
//! `recv()` with no timeout. While at least one span is open it wakes every
//! [`WriterConfig::checkpoint_interval`] to extend `last_seen` of the open
//! spans, which bounds what a crash can lose.
//!
//! Start-up runs crash recovery ([`crate::spans::recover_open_spans`])
//! before the thread starts; shutdown applies everything still queued,
//! closes all open spans with end reason `shutdown`, commits and closes the
//! connection (checkpointing the WAL).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::{Connection, TransactionBehavior};
use twologit_core::{
    EndReason, EventSink, ProviderEvent, SharedSink, SpanKey, TzOffsetMin, UtcMillis,
};

use crate::Database;
use crate::clock::Clock;
use crate::error::{Error, Result};
use crate::spans;

/// Tuning knobs (defaults suit the engine; tests shorten them).
#[derive(Debug, Clone)]
pub struct WriterConfig {
    /// Longest an event waits before it is committed.
    pub flush_interval: Duration,
    /// Commit as soon as this many events are queued.
    pub max_batch: usize,
    /// How often `last_seen` of open spans is persisted (only while any span
    /// is open).
    pub checkpoint_interval: Duration,
    /// Delay before retrying a failed commit.
    pub retry_interval: Duration,
    /// If commits keep failing, at most this many events are held in memory;
    /// beyond it the oldest are discarded with an error in the log.
    pub max_pending: usize,
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            flush_interval: Duration::from_secs(1),
            max_batch: 256,
            checkpoint_interval: Duration::from_secs(60),
            retry_interval: Duration::from_secs(5),
            max_pending: 100_000,
        }
    }
}

/// Counters since start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriterStats {
    /// Spans closed by crash recovery at start-up.
    pub recovered_spans: u64,
    pub events_applied: u64,
    /// Invalid events that were logged and skipped.
    pub events_rejected: u64,
    /// Imports skipped because `(source, external_id)` already existed.
    pub duplicates_ignored: u64,
    /// Events discarded because commits kept failing.
    pub events_dropped: u64,
    pub batches_committed: u64,
    pub commit_failures: u64,
    pub checkpoints: u64,
    /// Spans closed at shutdown.
    pub closed_at_shutdown: u64,
}

#[derive(Default)]
struct Counters {
    recovered_spans: AtomicU64,
    events_applied: AtomicU64,
    events_rejected: AtomicU64,
    duplicates_ignored: AtomicU64,
    events_dropped: AtomicU64,
    batches_committed: AtomicU64,
    commit_failures: AtomicU64,
    checkpoints: AtomicU64,
    closed_at_shutdown: AtomicU64,
}

impl Counters {
    fn snapshot(&self) -> WriterStats {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        WriterStats {
            recovered_spans: g(&self.recovered_spans),
            events_applied: g(&self.events_applied),
            events_rejected: g(&self.events_rejected),
            duplicates_ignored: g(&self.duplicates_ignored),
            events_dropped: g(&self.events_dropped),
            batches_committed: g(&self.batches_committed),
            commit_failures: g(&self.commit_failures),
            checkpoints: g(&self.checkpoints),
            closed_at_shutdown: g(&self.closed_at_shutdown),
        }
    }
}

fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

/// Callback receiving a command's result on the writer thread. Keep it
/// cheap (e.g. send on a channel).
pub type Reply<T> = Box<dyn FnOnce(Result<T>) + Send>;

/// A job run on the writer's connection, after pending events are flushed.
pub type Job = Box<dyn FnOnce(&mut Connection) + Send>;

enum Msg {
    Event(Box<ProviderEvent>),
    Flush(Reply<()>),
    CloseAllOpen {
        at_ms: UtcMillis,
        tz: TzOffsetMin,
        reason: EndReason,
        reply: Reply<usize>,
    },
    Exec(Job),
    Shutdown,
}

/// [`EventSink`] feeding the writer. Cheap to clone via [`SharedSink`].
struct WriterSink {
    tx: Sender<Msg>,
}

impl EventSink for WriterSink {
    fn emit(&self, event: ProviderEvent) {
        if self.tx.send(Msg::Event(Box::new(event))).is_err() {
            tracing::warn!("activity event dropped: the database writer has stopped");
        }
    }
}

/// Handle to the writer thread. Dropping it shuts the writer down (flushing
/// everything), like [`WriterHandle::shutdown`].
pub struct WriterHandle {
    tx: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
}

impl WriterHandle {
    /// Run crash recovery on `db`, then start the writer thread.
    pub fn start(mut db: Database, clock: Arc<dyn Clock>, config: WriterConfig) -> Result<Self> {
        let counters = Arc::new(Counters::default());
        let recovered = spans::recover_open_spans(db.connection_mut(), clock.now_ms())?;
        if recovered > 0 {
            tracing::warn!(
                spans = recovered,
                "closed spans left open by an engine that did not shut down cleanly"
            );
        }
        add(&counters.recovered_spans, recovered as u64);

        let (tx, rx) = mpsc::channel();
        let writer = Writer {
            local_device: db.device_id().to_owned(),
            db,
            clock,
            config,
            counters: counters.clone(),
            open: HashMap::new(),
            pending: Vec::new(),
            first_pending_at: None,
            retry_at: None,
            next_checkpoint: None,
        };
        let thread = std::thread::Builder::new()
            .name("2logit-db-writer".into())
            .spawn(move || writer.run(rx))
            .map_err(|source| Error::Io {
                path: Default::default(),
                source,
            })?;
        Ok(Self {
            tx,
            thread: Some(thread),
            counters,
        })
    }

    /// The sink providers emit into.
    pub fn sink(&self) -> SharedSink {
        Arc::new(WriterSink {
            tx: self.tx.clone(),
        })
    }

    pub fn stats(&self) -> WriterStats {
        self.counters.snapshot()
    }

    /// A cloneable handle for queueing jobs and closing spans from other
    /// threads (IPC write requests, power events). It does not keep the
    /// writer alive; after shutdown its calls fail with `WriterStopped`.
    pub fn client(&self) -> WriterClient {
        WriterClient {
            tx: self.tx.clone(),
        }
    }

    fn send(&self, msg: Msg) -> Result<()> {
        self.tx.send(msg).map_err(|_| Error::WriterStopped)
    }

    /// Commit everything queued so far; `reply` runs on the writer thread.
    pub fn flush(&self, reply: impl FnOnce(Result<()>) + Send + 'static) {
        if let Err(Msg::Flush(reply)) = self.tx.send(Msg::Flush(Box::new(reply))).map_err(|e| e.0) {
            reply(Err(Error::WriterStopped));
        }
    }

    /// Blocking form of [`WriterHandle::flush`].
    pub fn flush_blocking(&self) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.flush(move |r| {
            let _ = tx.send(r);
        });
        rx.recv().map_err(|_| Error::WriterStopped)?
    }

    /// Close every open span on this device at `at_ms` with `reason` (after
    /// flushing queued events). For sleep/lock handling (Features 3/10).
    /// Providers must start new spans afterwards; their old keys are gone.
    pub fn close_all_open(
        &self,
        at_ms: UtcMillis,
        tz: TzOffsetMin,
        reason: EndReason,
        reply: impl FnOnce(Result<usize>) + Send + 'static,
    ) {
        let msg = Msg::CloseAllOpen {
            at_ms,
            tz,
            reason,
            reply: Box::new(reply),
        };
        if let Err(mpsc::SendError(Msg::CloseAllOpen { reply, .. })) = self.tx.send(msg) {
            reply(Err(Error::WriterStopped));
        }
    }

    /// Blocking form of [`WriterHandle::close_all_open`].
    pub fn close_all_open_blocking(
        &self,
        at_ms: UtcMillis,
        tz: TzOffsetMin,
        reason: EndReason,
    ) -> Result<usize> {
        let (tx, rx) = mpsc::channel();
        self.close_all_open(at_ms, tz, reason, move |r| {
            let _ = tx.send(r);
        });
        rx.recv().map_err(|_| Error::WriterStopped)?
    }

    /// Run `job` on the writer's connection after flushing queued events
    /// (user edits, maintenance). The job owns its transaction. A panic in
    /// the job is caught and logged.
    ///
    /// The job runs on the writer thread: it must not call
    /// [`WriterHandle::flush_blocking`], [`WriterHandle::exec_blocking`] or
    /// [`WriterHandle::close_all_open_blocking`] (they would wait for the
    /// thread that is running the job, a deadlock). The same applies to
    /// reply callbacks.
    pub fn exec(&self, job: impl FnOnce(&mut Connection) + Send + 'static) -> Result<()> {
        self.send(Msg::Exec(Box::new(job)))
    }

    /// Blocking helper around [`WriterHandle::exec`] returning the job's result.
    pub fn exec_blocking<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection) -> Result<R> + Send + 'static,
    ) -> Result<R> {
        let (tx, rx) = mpsc::channel();
        self.exec(move |conn| {
            let _ = tx.send(job(conn));
        })?;
        rx.recv().map_err(|_| Error::WriterStopped)?
    }

    /// Apply everything queued, close open spans (`shutdown`), commit, close
    /// the database and stop the thread. Blocks until done (normally a few
    /// milliseconds).
    pub fn shutdown(mut self) -> WriterStats {
        self.stop();
        self.counters.snapshot()
    }

    fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = self.tx.send(Msg::Shutdown);
            if thread.join().is_err() {
                tracing::error!("the database writer thread panicked");
            }
        }
    }
}

impl Drop for WriterHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// See [`WriterHandle::client`]. Same semantics (and the same rule that
/// jobs and replies must not call blocking writer methods) as the
/// corresponding [`WriterHandle`] methods.
#[derive(Clone)]
pub struct WriterClient {
    tx: Sender<Msg>,
}

impl WriterClient {
    /// Like [`WriterHandle::exec`].
    pub fn exec(&self, job: impl FnOnce(&mut Connection) + Send + 'static) -> Result<()> {
        self.tx
            .send(Msg::Exec(Box::new(job)))
            .map_err(|_| Error::WriterStopped)
    }

    /// Like [`WriterHandle::close_all_open`].
    pub fn close_all_open(
        &self,
        at_ms: UtcMillis,
        tz: TzOffsetMin,
        reason: EndReason,
        reply: impl FnOnce(Result<usize>) + Send + 'static,
    ) {
        let msg = Msg::CloseAllOpen {
            at_ms,
            tz,
            reason,
            reply: Box::new(reply),
        };
        if let Err(mpsc::SendError(Msg::CloseAllOpen { reply, .. })) = self.tx.send(msg) {
            reply(Err(Error::WriterStopped));
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct OpenSpan {
    id: i64,
}

struct Writer {
    db: Database,
    clock: Arc<dyn Clock>,
    config: WriterConfig,
    counters: Arc<Counters>,
    local_device: String,
    /// Provider handle -> open span row.
    open: HashMap<SpanKey, OpenSpan>,
    pending: Vec<ProviderEvent>,
    first_pending_at: Option<Instant>,
    /// After a failed commit: no new attempt before this.
    retry_at: Option<Instant>,
    /// Set while any span is open.
    next_checkpoint: Option<Instant>,
}

/// Outcome of applying one event.
enum Applied {
    Ok,
    Duplicate,
}

impl Writer {
    fn run(mut self, rx: Receiver<Msg>) {
        tracing::debug!("database writer started");
        loop {
            let msg = match self.next_deadline() {
                None => rx.recv().ok(),
                Some(deadline) => {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    match rx.recv_timeout(wait) {
                        Ok(msg) => Some(msg),
                        Err(RecvTimeoutError::Timeout) => {
                            self.on_timer();
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => None,
                    }
                }
            };
            match msg {
                Some(Msg::Shutdown) | None => {
                    // Apply anything that raced with the shutdown request.
                    while let Ok(msg) = rx.try_recv() {
                        if !matches!(msg, Msg::Shutdown) {
                            self.handle(msg);
                        }
                    }
                    self.finish();
                    break;
                }
                Some(msg) => self.handle(msg),
            }
        }
        tracing::debug!("database writer stopped");
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Event(event) => {
                if self.pending.is_empty() {
                    self.first_pending_at = Some(Instant::now());
                }
                self.pending.push(*event);
                // After a failed commit, wait for retry_at instead of
                // retrying on every incoming event.
                let retry_allowed = self.retry_at.is_none_or(|t| Instant::now() >= t);
                if self.pending.len() >= self.config.max_batch && retry_allowed {
                    let _ = self.flush();
                }
            }
            Msg::Flush(reply) => {
                let result = self.flush();
                guarded("flush reply", || reply(result));
            }
            Msg::CloseAllOpen {
                at_ms,
                tz,
                reason,
                reply,
            } => {
                let result = self
                    .flush()
                    .and_then(|()| self.close_all(at_ms, tz, reason));
                guarded("close-all reply", || reply(result));
            }
            Msg::Exec(job) => {
                if let Err(e) = self.flush() {
                    tracing::warn!(error = %e, "running a writer job with events still pending");
                }
                let conn = self.db.connection_mut();
                guarded("writer job", || job(conn));
                // A job that panicked inside its own transaction normally
                // rolls back while unwinding; make sure nothing is left open.
                let conn = self.db.connection_mut();
                if !conn.is_autocommit() {
                    tracing::error!("a writer job left a transaction open; rolling it back");
                    if let Err(e) = conn.execute_batch("ROLLBACK") {
                        tracing::error!(error = %e, "could not roll back");
                    }
                }
                // The job may have opened a span itself (a manual timer);
                // the checkpoint stops again when nothing is open.
                if self.next_checkpoint.is_none() {
                    self.next_checkpoint = Some(Instant::now() + self.config.checkpoint_interval);
                }
            }
            Msg::Shutdown => {}
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let flush = self.first_pending_at.map(|t| {
            let due = t + self.config.flush_interval;
            match self.retry_at {
                Some(retry) => due.max(retry),
                None => due,
            }
        });
        match (flush, self.next_checkpoint) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn on_timer(&mut self) {
        let now = Instant::now();
        let flush_due = self
            .next_deadline()
            .is_some_and(|d| d <= now && !self.pending.is_empty());
        if flush_due {
            let _ = self.flush();
        }
        if self.next_checkpoint.is_some_and(|t| t <= now) {
            self.checkpoint();
        }
        // A failed flush leaves first_pending_at in the past; retry_at
        // pushes the next attempt out, so this never spins.
    }

    /// Commit all pending events in one transaction.
    fn flush(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let snapshot = self.open.clone();
        let now = self.clock.now_ms();
        let (result, applied, rejected, duplicates) = {
            let Writer {
                db,
                open,
                pending,
                local_device,
                ..
            } = self;
            commit_batch(db.connection_mut(), pending, open, local_device, now)
        };
        match result {
            Ok(()) => {
                let n = self.pending.len();
                self.pending.clear();
                self.first_pending_at = None;
                self.retry_at = None;
                add(&self.counters.events_applied, applied);
                add(&self.counters.events_rejected, rejected);
                add(&self.counters.duplicates_ignored, duplicates);
                add(&self.counters.batches_committed, 1);
                tracing::trace!(events = n, "committed batch");
                self.update_checkpoint_schedule();
                Ok(())
            }
            Err(e) => {
                self.open = snapshot;
                add(&self.counters.commit_failures, 1);
                self.retry_at = Some(Instant::now() + self.config.retry_interval);
                tracing::error!(
                    error = %e,
                    pending = self.pending.len(),
                    "could not commit activity events; will retry"
                );
                self.enforce_pending_cap();
                Err(e)
            }
        }
    }

    fn enforce_pending_cap(&mut self) {
        let cap = self.config.max_pending.max(1);
        if self.pending.len() > cap {
            let excess = self.pending.len() - cap;
            self.pending.drain(..excess);
            add(&self.counters.events_dropped, excess as u64);
            tracing::error!(
                dropped = excess,
                "discarded the oldest activity events: the database has been failing to commit"
            );
        }
    }

    fn update_checkpoint_schedule(&mut self) {
        // `checkpoint` ends the schedule once nothing is open any more.
        if !self.open.is_empty() && self.next_checkpoint.is_none() {
            self.next_checkpoint = Some(Instant::now() + self.config.checkpoint_interval);
        }
    }

    fn checkpoint(&mut self) {
        // Pending events first, so spans they close are not extended. If
        // that failed, the database is in trouble (or the spans those events
        // close would be extended): skip this checkpoint.
        if self.flush().is_err() {
            self.next_checkpoint = Some(Instant::now() + self.config.checkpoint_interval);
            return;
        }
        let now = self.clock.now_ms();
        self.next_checkpoint = None;
        match spans::checkpoint_open(self.db.connection_mut(), &self.local_device, now) {
            Ok(0) => return,
            Ok(n) => {
                add(&self.counters.checkpoints, 1);
                tracing::trace!(spans = n, "checkpointed open spans");
            }
            Err(e) => tracing::error!(error = %e, "could not checkpoint open spans"),
        }
        self.next_checkpoint = Some(Instant::now() + self.config.checkpoint_interval);
    }

    fn close_all(&mut self, at_ms: UtcMillis, tz: TzOffsetMin, reason: EndReason) -> Result<usize> {
        let now = self.clock.now_ms();
        let n = spans::close_all_open(
            self.db.connection_mut(),
            &self.local_device,
            at_ms,
            tz,
            reason,
            now,
        )?;
        self.open.clear();
        self.next_checkpoint = None;
        if n > 0 {
            tracing::info!(spans = n, reason = %reason, "closed all open spans");
        }
        Ok(n)
    }

    fn finish(&mut self) {
        for attempt in 1..=3 {
            match self.flush() {
                Ok(()) => break,
                Err(_) if attempt < 3 => std::thread::sleep(Duration::from_millis(200)),
                Err(e) => {
                    add(&self.counters.events_dropped, self.pending.len() as u64);
                    tracing::error!(
                        error = %e,
                        lost = self.pending.len(),
                        "activity events could not be saved at shutdown"
                    );
                }
            }
        }
        let (at, tz) = (self.clock.now_ms(), self.clock.tz_offset_min());
        match self.close_all(at, tz, EndReason::Shutdown) {
            Ok(n) => add(&self.counters.closed_at_shutdown, n as u64),
            Err(e) => tracing::error!(
                error = %e,
                "could not close open spans at shutdown; they will be recovered at the next start"
            ),
        }
    }
}

/// Apply `events` in one IMMEDIATE transaction, each in its own savepoint.
/// Returns (commit result, applied, rejected, duplicates). On a commit
/// failure the caller restores `open`.
fn commit_batch(
    conn: &mut Connection,
    events: &[ProviderEvent],
    open: &mut HashMap<SpanKey, OpenSpan>,
    local_device: &str,
    now: UtcMillis,
) -> (Result<()>, u64, u64, u64) {
    let (mut applied, mut rejected, mut duplicates) = (0, 0, 0);
    let result = (|| -> Result<()> {
        let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for event in events {
            let sp = tx.savepoint()?;
            match apply_event(&sp, event, open, local_device, now) {
                Ok(outcome) => {
                    sp.commit()?;
                    applied += 1;
                    if matches!(outcome, Applied::Duplicate) {
                        duplicates += 1;
                    }
                }
                // Disk full, I/O error, busy, ...: not the event's fault.
                // Abort the whole batch so it is kept and retried.
                Err(e) if e.is_environmental() => return Err(e),
                Err(e) => {
                    // Default drop behaviour: roll back to and release the savepoint.
                    sp.finish()?;
                    rejected += 1;
                    tracing::warn!(error = %e, event = event_name(event), "rejected activity event");
                }
            }
        }
        tx.commit()?;
        Ok(())
    })();
    (result, applied, rejected, duplicates)
}

fn event_name(event: &ProviderEvent) -> &'static str {
    match event {
        ProviderEvent::RegisterSource { .. } => "register_source",
        ProviderEvent::SpanStarted(_) => "span_started",
        ProviderEvent::SpanHeartbeat { .. } => "span_heartbeat",
        ProviderEvent::SpanEnded { .. } => "span_ended",
        ProviderEvent::SpanImported(_) => "span_imported",
        _ => "unknown",
    }
}

/// Event times may lie at most this far in the future (clock skew between
/// threads, a provider rounding up); later times are clamped to "now".
const FUTURE_SLACK_MS: UtcMillis = 60_000;

/// Clamp a time that lies implausibly far in the future to `now`.
fn clamp_future(at: UtcMillis, now: UtcMillis, what: &'static str) -> UtcMillis {
    if at > now.saturating_add(FUTURE_SLACK_MS) {
        tracing::warn!(
            field = what,
            ahead_ms = at - now,
            "event time is in the future; clamped to now"
        );
        now
    } else {
        at
    }
}

/// Run a callback, logging instead of propagating a panic, so a faulty
/// reply or job cannot kill the writer thread.
fn guarded(what: &'static str, f: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
        tracing::error!(
            callback = what,
            "a writer callback panicked; the writer continues"
        );
    }
}

/// Apply one event. All SQL runs before `open` is changed, so a failed
/// event leaves the map untouched.
fn apply_event(
    conn: &Connection,
    event: &ProviderEvent,
    open: &mut HashMap<SpanKey, OpenSpan>,
    local_device: &str,
    now: UtcMillis,
) -> Result<Applied> {
    match event {
        ProviderEvent::RegisterSource {
            id,
            kind,
            display_name,
        } => {
            spans::ensure_source(conn, id, *kind, display_name)?;
            Ok(Applied::Ok)
        }
        ProviderEvent::SpanStarted(start) => {
            if open.contains_key(&start.key) {
                return Err(Error::Conflict(format!(
                    "span key {} is already open",
                    start.key
                )));
            }
            let parent = match &start.parent {
                Some(key) => match open.get(key) {
                    Some(p) => Some(p.id),
                    None => {
                        tracing::debug!(parent = %key, "parent span is not open; storing without it");
                        None
                    }
                },
                None => None,
            };
            let subject_id = spans::resolve_subject(conn, &start.subject, now)?;
            let clamped;
            let start = if start.at_ms > now.saturating_add(FUTURE_SLACK_MS) {
                let mut copy = start.clone();
                copy.at_ms = clamp_future(start.at_ms, now, "start");
                clamped = copy;
                &clamped
            } else {
                start
            };
            let id = spans::insert_open_span(conn, start, subject_id, local_device, parent, now)?;
            open.insert(start.key.clone(), OpenSpan { id });
            Ok(Applied::Ok)
        }
        ProviderEvent::SpanHeartbeat { key, at_ms } => {
            let span = open
                .get(key)
                .ok_or_else(|| Error::NotFound(format!("span key {key} is not open")))?;
            spans::touch_span(conn, span.id, clamp_future(*at_ms, now, "heartbeat"))?;
            Ok(Applied::Ok)
        }
        ProviderEvent::SpanEnded {
            key,
            at_ms,
            tz_offset_min,
            reason,
        } => {
            let span = *open
                .get(key)
                .ok_or_else(|| Error::NotFound(format!("span key {key} is not open")))?;
            let at = clamp_future(*at_ms, now, "end");
            spans::close_span(conn, span.id, at, *tz_offset_min, *reason, now)?;
            open.remove(key);
            Ok(Applied::Ok)
        }
        ProviderEvent::SpanImported(span) => {
            let device = spans::resolve_device(conn, local_device, &span.device, now)?;
            let subject_id = spans::resolve_subject(conn, &span.subject, now)?;
            let clamped;
            let span = if span.end_ms > now.saturating_add(FUTURE_SLACK_MS) {
                let mut copy = span.clone();
                copy.start_ms = clamp_future(span.start_ms, now, "import start");
                copy.end_ms = clamp_future(span.end_ms, now, "import end");
                clamped = copy;
                &clamped
            } else {
                span
            };
            if spans::insert_imported_span(conn, span, subject_id, &device, now)? {
                Ok(Applied::Ok)
            } else {
                tracing::debug!(source = %span.source, "import already present; ignored");
                Ok(Applied::Duplicate)
            }
        }
        _ => Err(Error::NotFound("unsupported event".into())),
    }
}
