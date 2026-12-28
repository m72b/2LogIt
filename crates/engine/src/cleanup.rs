//! "Clean up old entries" (protocol 15): delete what 0.7.0's gate
//! ([`crate::apps::gate`]) no longer stores, after copying the database.
//!
//! The work runs on the writer's connection as several jobs: first the count
//! and the copy, then one job per batch of deletions. Between two jobs the
//! writer commits the events that arrived meanwhile, so tracking is held up
//! for one batch at most. The steps run on a blocking thread that is not
//! cancelled when the IPC caller gives up, so a run always finishes.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::Connection;
use twologit_ipc::model::{CleanupCounts, CleanupResult};
use twologit_ipc::{ErrorCode, QueryFuture, Response};
use twologit_storage::{Clock, Error as StorageError, WriterClient, cleanup};

use crate::apps::gate::HOST_EXECUTABLES;

pub(crate) struct Cleanup {
    pub writer: WriterClient,
    pub clock: Arc<dyn Clock>,
    pub db_path: PathBuf,
    /// Set while a run is going on.
    pub running: Arc<AtomicBool>,
}

/// Clears the running flag however the run ends.
struct Running(Arc<AtomicBool>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Cleanup {
    pub fn run(&self) -> QueryFuture {
        if self.running.swap(true, Ordering::SeqCst) {
            return Box::pin(async {
                Response::error(ErrorCode::Conflict, "a clean-up is already running")
            });
        }
        let guard = Running(self.running.clone());
        let (writer, clock, path) = (
            self.writer.clone(),
            self.clock.clone(),
            self.db_path.clone(),
        );
        Box::pin(async move {
            let done = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                run_blocking(&writer, clock.as_ref(), path)
            });
            match done.await {
                Ok(Ok(result)) => Response::CleanupDone(result),
                Ok(Err(StorageError::Backup(e))) => {
                    tracing::warn!(error = %e, "could not copy the database; nothing was deleted");
                    let message = if e == "DiskFull" {
                        "there is not enough free disk space for the copy of the database; \
                         nothing was deleted"
                    } else {
                        "the copy of the database could not be made; nothing was deleted"
                    };
                    Response::error(ErrorCode::Internal, message)
                }
                Ok(Err(StorageError::WriterStopped)) | Err(_) => Response::error(
                    ErrorCode::Unavailable,
                    "the engine is not accepting changes right now",
                ),
                Ok(Err(e)) => {
                    tracing::error!(error = %e, "the clean-up failed");
                    Response::error(
                        ErrorCode::Internal,
                        "the clean-up stopped; what was deleted is in the copy. Try again.",
                    )
                }
            }
        })
    }
}

/// Run `job` on the writer and wait for it (never on the writer thread).
fn exec<R: Send + 'static>(
    writer: &WriterClient,
    job: impl FnOnce(&mut Connection) -> twologit_storage::Result<R> + Send + 'static,
) -> twologit_storage::Result<R> {
    let (tx, rx) = std::sync::mpsc::channel();
    writer.exec(move |conn| {
        let _ = tx.send(job(conn));
    })?;
    rx.recv().map_err(|_| StorageError::WriterStopped)?
}

fn run_blocking(
    writer: &WriterClient,
    clock: &dyn Clock,
    path: PathBuf,
) -> twologit_storage::Result<CleanupResult> {
    let now = clock.now_ms();
    let prepared = exec(writer, move |conn| {
        cleanup::prepare(conn, &path, HOST_EXECUTABLES, now)
    })?;
    let Some(backup) = prepared.backup else {
        tracing::info!("clean-up: nothing to delete");
        return Ok(CleanupResult::default());
    };
    tracing::info!(
        entries = prepared.counts.total,
        "copied the database before cleaning up"
    );
    let mut deleted = CleanupCounts::default();
    for ids in prepared.ids.chunks(cleanup::DEFAULT_BATCH) {
        let (ids, now) = (ids.to_vec(), clock.now_ms());
        deleted.merge(&exec(writer, move |conn| {
            cleanup::delete_batch(conn, HOST_EXECUTABLES, &ids, now)
        })?);
    }
    tracing::info!(
        app_foreground = deleted.app_foreground,
        web_active = deleted.web_active,
        app_running = deleted.app_running,
        "cleaned up old entries"
    );
    Ok(CleanupResult {
        deleted,
        backup_path: Some(backup.to_string_lossy().into_owned()),
    })
}
