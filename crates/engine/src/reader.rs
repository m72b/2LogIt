//! Answers IPC data queries on a dedicated thread with its own read-only
//! SQLite connection.
//!
//! Why not route reads through the writer: a slow inspection query (a year
//! of totals) would delay event ingestion and checkpoints, and why not run
//! them on the IPC runtime thread: SQLite I/O would stall every other
//! connection. With WAL, this reader never blocks the writer and vice versa.
//! The thread sleeps in `recv()` when idle (no CPU), and the connection is
//! only opened on the first query, so an engine whose dashboard is never
//! opened pays nothing but an idle thread.
//!
//! Abandoned queries never pile up: when the caller drops the future (IPC
//! query timeout, client gone, server stopping), a query still waiting in
//! the queue is skipped, and the query currently running is interrupted
//! (`sqlite3_interrupt`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::InterruptHandle;
use tokio::sync::oneshot;
use twologit_ipc::model::CleanupPreview;
use twologit_ipc::{DataQuery, ErrorCode, QueryFuture, Response};

use crate::media::covers::CoverCache;
use twologit_storage::{
    Clock, Error as StorageError, ReadOnlyDatabase, cleanup, game_queries, media_queries, queries,
};

struct Job {
    id: u64,
    query: DataQuery,
    reply: oneshot::Sender<Response>,
}

/// The read connection is closed after this long without a query.
const IDLE_CLOSE: Duration = Duration::from_secs(60);

/// State shared between the query futures and the reader thread.
#[derive(Default)]
struct Shared {
    /// The job being executed and how to interrupt it.
    running: Mutex<Option<(u64, InterruptHandle)>>,
    next_id: AtomicU64,
    /// Queries executed / skipped because nobody waited any more /
    /// interrupted while running.
    executed: AtomicU64,
    skipped: AtomicU64,
    interrupted: AtomicU64,
}

pub struct Reader {
    tx: Mutex<Option<Sender<Job>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    shared: Arc<Shared>,
}

/// Interrupts the job's query if the future is dropped before the answer.
struct CancelOnDrop {
    id: u64,
    shared: Arc<Shared>,
    done: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // Holding the lock: the thread clears `running` under it before it
        // starts the next job, so this can never hit another query.
        let running = self
            .shared
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((id, handle)) = running.as_ref() {
            if *id == self.id {
                handle.interrupt();
            }
        }
    }
}

impl Reader {
    /// Without in-memory song covers (tests).
    #[cfg(test)]
    pub fn start(db_path: PathBuf, clock: Arc<dyn Clock>) -> std::io::Result<Arc<Self>> {
        Self::start_with_covers(db_path, clock, Arc::new(CoverCache::new(false)))
    }

    /// Like [`Reader::start`]; `get_song_covers` also answers from the
    /// in-memory (Spotify) covers of `covers`.
    pub fn start_with_covers(
        db_path: PathBuf,
        clock: Arc<dyn Clock>,
        covers: Arc<CoverCache>,
    ) -> std::io::Result<Arc<Self>> {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("2logit-db-reader".into())
            .spawn(move || run(rx, db_path, (clock, covers), thread_shared))?;
        Ok(Arc::new(Self {
            tx: Mutex::new(Some(tx)),
            thread: Mutex::new(Some(thread)),
            shared,
        }))
    }

    /// Queue a query; the future resolves with its response. Dropping the
    /// future cancels the query (skipped if queued, interrupted if running).
    pub fn query(&self, query: DataQuery) -> QueryFuture {
        let (reply_tx, reply_rx) = oneshot::channel();
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let sent = self
            .tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|tx| {
                tx.send(Job {
                    id,
                    query,
                    reply: reply_tx,
                })
                .is_ok()
            });
        let guard = CancelOnDrop {
            id,
            shared: self.shared.clone(),
            done: !sent,
        };
        Box::pin(async move {
            // Bind the whole guard: with edition-2024 disjoint captures,
            // using only `guard.done` would move just that field into the
            // future and drop the guard (and its cancellation) right away.
            let mut guard = guard;
            if !sent {
                return unavailable();
            }
            let response = reply_rx.await.unwrap_or_else(|_| unavailable());
            guard.done = true;
            response
        })
    }

    /// (executed, skipped, interrupted) query counts since start.
    pub fn counters(&self) -> (u64, u64, u64) {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        (
            g(&self.shared.executed),
            g(&self.shared.skipped),
            g(&self.shared.interrupted),
        )
    }

    /// Close the connection and end the thread (queued queries are answered
    /// first). Idempotent.
    pub fn stop(&self) {
        drop(
            self.tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(thread) = thread {
            if thread.join().is_err() {
                tracing::error!("the database reader thread panicked");
            }
            let (executed, skipped, interrupted) = self.counters();
            tracing::debug!(executed, skipped, interrupted, "database reader stopped");
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop();
    }
}

fn unavailable() -> Response {
    Response::error(
        ErrorCode::Unavailable,
        "the engine is not serving data right now",
    )
}

fn run(
    rx: Receiver<Job>,
    db_path: PathBuf,
    (clock, covers): (Arc<dyn Clock>, Arc<CoverCache>),
    shared: Arc<Shared>,
) {
    let mut db: Option<ReadOnlyDatabase> = None;
    loop {
        // While a connection is open, wait at most IDLE_CLOSE for the next
        // query, then close it (one wake-up after the dashboard goes quiet,
        // not a periodic timer). Without a connection, block indefinitely.
        let job = if db.is_some() {
            match rx.recv_timeout(IDLE_CLOSE) {
                Ok(job) => job,
                Err(RecvTimeoutError::Timeout) => {
                    db = None;
                    tracing::debug!("closed the idle read connection");
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(job) => job,
                Err(_) => break,
            }
        };
        let Job { id, query, reply } = job;
        if reply.is_closed() {
            // The caller gave up while this waited in the queue.
            shared.skipped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if db.is_none() {
            match ReadOnlyDatabase::open(&db_path) {
                Ok(opened) => db = Some(opened),
                Err(e) => tracing::error!(error = %e, "could not open the database for reading"),
            }
        }
        let response = match &db {
            Some(db) => {
                *shared
                    .running
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) =
                    Some((id, db.connection().get_interrupt_handle()));
                let (response, interrupted) =
                    guarded(|| answer(db, query, clock.as_ref(), &covers));
                *shared
                    .running
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = None;
                shared.executed.fetch_add(1, Ordering::Relaxed);
                if interrupted {
                    shared.interrupted.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!("interrupted an abandoned data query");
                }
                response
            }
            None => unavailable(),
        };
        // The client may have gone; nothing to do then.
        let _ = reply.send(response);
    }
    tracing::debug!("database reader stopped");
}

/// Run one query's answer; a panic (a bug in a query) is logged and answered
/// with `internal` instead of ending the reader thread.
fn guarded(f: impl FnOnce() -> (Response, bool)) -> (Response, bool) {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
        tracing::error!("a data query panicked; the reader continues");
        (
            Response::error(ErrorCode::Internal, "the query failed; see the engine log"),
            false,
        )
    })
}

/// Answer one query; the flag says whether it was interrupted.
fn answer(
    db: &ReadOnlyDatabase,
    query: DataQuery,
    clock: &dyn Clock,
    covers: &CoverCache,
) -> (Response, bool) {
    let conn = db.connection();
    let result = match query {
        DataQuery::DbInfo => queries::db_info(conn, db.path()).map(Response::DbInfo),
        DataQuery::Devices => queries::list_devices(conn).map(|items| Response::Devices { items }),
        DataQuery::Sources => queries::list_sources(conn).map(|items| Response::Sources { items }),
        DataQuery::Categories => {
            queries::list_categories(conn).map(|items| Response::Categories { items })
        }
        DataQuery::Subjects(q) => queries::list_subjects(conn, &q).map(Response::Subjects),
        DataQuery::Spans(q) => queries::list_spans(conn, &q).map(Response::Spans),
        DataQuery::Span { id } => queries::get_span(conn, id).and_then(|detail| {
            detail
                .map(|d| Response::Span(Box::new(d)))
                .ok_or_else(|| StorageError::NotFound(format!("span {id} does not exist")))
        }),
        DataQuery::Totals(q) => queries::totals(conn, &q, clock.now_ms()).map(Response::Totals),
        DataQuery::ReportTotals(q) => {
            queries::report_totals(conn, &q, clock.now_ms()).map(Response::ReportTotals)
        }
        DataQuery::ActivityDaily(q) => queries::activity_daily(conn, &q, clock.now_ms())
            .map(|durations_ms| Response::ActivityDaily { durations_ms }),
        DataQuery::GameCandidates => game_queries::list_candidates(conn, clock.now_ms())
            .map(|items| Response::GameCandidates { items }),
        DataQuery::Games(q) => {
            game_queries::list_games(conn, &q, clock.now_ms()).map(Response::Games)
        }
        DataQuery::GamesDaily(q) => {
            game_queries::games_daily(conn, &q, clock.now_ms()).map(Response::GamesDaily)
        }
        DataQuery::MediaDaily(q) => {
            media_queries::media_daily(conn, &q, clock.now_ms()).map(Response::MediaDaily)
        }
        DataQuery::MediaSessions(q) => {
            media_queries::media_sessions(conn, &q, clock.now_ms()).map(Response::MediaSessions)
        }
        DataQuery::MediaViewsDaily(q) => {
            media_queries::media_views_daily(conn, &q).map(Response::MediaViewsDaily)
        }
        DataQuery::MediaLibrary(q) => {
            media_queries::list_media(conn, &q, clock.now_ms()).map(Response::MediaLibrary)
        }
        DataQuery::Books(q) => twologit_storage::books::list_books(conn, &q).map(Response::Books),
        DataQuery::Book { id } => twologit_storage::books::get_book(conn, id).and_then(|book| {
            book.map(Response::Book)
                .ok_or_else(|| StorageError::NotFound(format!("book {id} does not exist")))
        }),
        DataQuery::NextEpisodes(q) => twologit_storage::calendar::list_next_episodes(
            conn,
            &q,
            crate::servers::stremio::show_name_key,
        )
        .map(Response::NextEpisodes),
        DataQuery::Letterboxd(q) => {
            twologit_storage::letterboxd::list_movies(conn, &q, clock.now_ms())
                .map(Response::Letterboxd)
        }
        DataQuery::ImportedTitle { subject_id } => {
            twologit_storage::lists::imported_title(conn, subject_id).map(Response::ImportedTitle)
        }
        DataQuery::SongCovers(q) => {
            crate::media::covers::answer(conn, &q, covers).map(Response::SongCovers)
        }
        DataQuery::CleanupPreview => {
            cleanup::preview(conn, crate::apps::gate::HOST_EXECUTABLES, clock.now_ms()).map(
                |entries| {
                    Response::CleanupPreview(CleanupPreview {
                        entries,
                        db_file_bytes: std::fs::metadata(db.path()).map_or(0, |m| m.len()),
                    })
                },
            )
        }
    };
    match result {
        Ok(response) => (response, false),
        Err(StorageError::Invalid(v)) => {
            (Response::error(ErrorCode::BadRequest, v.to_string()), false)
        }
        Err(StorageError::NotFound(m)) => (Response::error(ErrorCode::NotFound, m), false),
        Err(StorageError::Sqlite(rusqlite::Error::SqliteFailure(f, _)))
            if f.code == rusqlite::ErrorCode::OperationInterrupted =>
        {
            (
                Response::error(ErrorCode::Unavailable, "the query was cancelled"),
                true,
            )
        }
        Err(other) => {
            tracing::error!(error = %other, "data query failed");
            (
                Response::error(ErrorCode::Internal, "the query failed; see the engine log"),
                false,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use twologit_ipc::model::{SpanQuery, TotalsGroupBy, TotalsQuery};
    use twologit_storage::{Database, UtcClock};

    use super::*;

    /// A database with enough spans that a totals query takes a while.
    fn big_db(rows: u32) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("2logit.db");
        let db = Database::open(&path).unwrap();
        let c = db.connection();
        c.execute(
            "INSERT INTO subjects (uuid, kind, canonical_key, detected_name, created_utc_ms,
                                   updated_utc_ms)
             VALUES ('00000000-0000-4000-8000-000000000001', 'application', 'a.exe', 'A', 0, 0)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO activity_spans (uuid, subject_id, kind, device_id, source_id,
                 start_utc_ms, end_utc_ms, last_seen_utc_ms, start_tz_offset_min,
                 end_tz_offset_min, tracking_method, confidence, status, end_reason,
                 created_utc_ms, updated_utc_ms)
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             SELECT printf('%08x-0000-4000-8000-%012x', i, i), 1,
                    CASE i % 2 WHEN 0 THEN 'app_running' ELSE 'app_foreground' END,
                    ?1, 'manual', i * 10, i * 10 + 7, i * 10 + 7, 0, 0, 'manual', 'exact',
                    'closed', 'exited', 0, 0
             FROM n",
            rusqlite::params![db.device_id(), rows],
        )
        .unwrap();
        (tmp, path)
    }

    fn slow_query() -> DataQuery {
        DataQuery::Totals(TotalsQuery {
            from_ms: 0,
            to_ms: i64::MAX / 2,
            group_by: TotalsGroupBy::Subject,
            limit: 10,
        })
    }

    #[test]
    fn a_panicking_query_is_answered_internal() {
        let (response, interrupted) = guarded(|| panic!("bug"));
        assert!(!interrupted);
        assert!(
            matches!(
                response,
                Response::Error {
                    code: ErrorCode::Internal,
                    ..
                }
            ),
            "{response:?}"
        );
    }

    #[tokio::test]
    async fn games_daily_with_extreme_times_is_a_bad_request() {
        let (_tmp, path) = big_db(1);
        let reader = Reader::start(path, Arc::new(UtcClock)).unwrap();
        for (from_ms, to_ms) in [(i64::MIN, i64::MAX), (-5, 10), (0, i64::MAX)] {
            let q = twologit_ipc::model::GamesDailyQuery {
                from_ms,
                to_ms,
                subject_id: None,
            };
            let r = reader.query(DataQuery::GamesDaily(q)).await;
            assert!(
                matches!(
                    r,
                    Response::Error {
                        code: ErrorCode::BadRequest,
                        ..
                    }
                ),
                "{r:?}"
            );
        }
        // The reader is still alive.
        assert!(matches!(
            reader.query(DataQuery::Devices).await,
            Response::Devices { .. }
        ));
        reader.stop();
    }

    #[tokio::test]
    async fn abandoned_queries_are_skipped_or_interrupted() {
        let (_tmp, path) = big_db(200_000);
        let reader = Reader::start(path, Arc::new(UtcClock)).unwrap();

        // How long the slow query takes when nobody cancels it.
        let started = Instant::now();
        let full = reader.query(slow_query()).await;
        let full_time = started.elapsed();
        assert!(matches!(full, Response::Totals(_)), "{full:?}");
        if full_time < Duration::from_millis(60) {
            eprintln!("slow query took only {full_time:?}; cannot test cancellation reliably");
            return;
        }

        // A queued query whose caller is gone is skipped.
        let running = reader.query(slow_query());
        let queued = reader.query(DataQuery::Spans(SpanQuery::default()));
        drop(queued);
        let _ = running.await;
        let _ = reader.query(DataQuery::Devices).await;
        let (_, skipped, _) = reader.counters();
        assert_eq!(skipped, 1);

        // A running query whose caller gives up is interrupted.
        let started = Instant::now();
        let abandoned = reader.query(slow_query());
        let _ = tokio::time::timeout(full_time / 6, abandoned).await;
        let quick = reader.query(DataQuery::Devices).await;
        assert!(matches!(quick, Response::Devices { .. }));
        assert!(
            started.elapsed() < full_time * 3 / 4,
            "the abandoned query was cut short ({:?} vs {full_time:?})",
            started.elapsed()
        );
        let (_, _, interrupted) = reader.counters();
        assert_eq!(interrupted, 1);
        reader.stop();
    }
}
