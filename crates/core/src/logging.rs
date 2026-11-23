//! File logging with daily rotation, bounded retention and a non-blocking
//! writer. Nothing is written to stdout/stderr (the engine has no console).
//!
//! Policy: never log personal content (window titles, URLs, file paths of
//! user documents, media titles). Log events, counts, durations and error
//! kinds only.

use tracing::level_filters::LevelFilter;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{Builder, Rotation};

use crate::config::LoggingConfig;
use crate::error::{Error, Result};
use crate::paths::AppPaths;

/// Keeps the background log writer alive; dropping it flushes pending lines.
/// Hold it for the whole process lifetime.
#[must_use = "dropping the guard stops logging and flushes the buffer"]
pub struct LogGuard {
    _worker: WorkerGuard,
}

/// Install the global tracing subscriber writing to `<data dir>/logs`.
pub fn init(paths: &AppPaths, config: &LoggingConfig) -> Result<LogGuard> {
    init_with(
        paths,
        config.level_filter()?,
        Some(config.max_files as usize),
    )
}

/// Install a logger before the config has been read (or when reading it
/// failed), so early start-up outcomes still reach the log file: level
/// `info`, same directory and file naming as [`init`], and *no* pruning of
/// old files (the configured retention is unknown at this point).
pub fn init_early(paths: &AppPaths) -> Result<LogGuard> {
    init_with(paths, LevelFilter::INFO, None)
}

fn init_with(paths: &AppPaths, level: LevelFilter, max_files: Option<usize>) -> Result<LogGuard> {
    let dir = paths.log_dir();
    std::fs::create_dir_all(&dir).map_err(Error::io("creating log directory", &dir))?;

    let mut builder = Builder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix("2logit")
        .filename_suffix("log");
    if let Some(max) = max_files {
        builder = builder.max_log_files(max);
    }
    let appender = builder
        .build(&dir)
        .map_err(|e| Error::Logging(e.to_string()))?;
    let (writer, worker) = tracing_appender::non_blocking(appender);

    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_max_level(level)
        .with_target(true)
        .try_init()
        .map_err(|e| Error::Logging(e.to_string()))?;

    Ok(LogGuard { _worker: worker })
}

/// Route panics into the log instead of vanishing (the engine has no
/// console). Call after [`init`].
///
/// Release builds log only the location: a panic message can embed arbitrary
/// data (for example a value being processed), which must not reach the log.
/// Debug builds also log the message.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "<unknown>".to_owned());
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("<unnamed>");
        if cfg!(debug_assertions) {
            let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_owned()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "<non-string panic payload>".to_owned()
            };
            tracing::error!(thread, %location, "panic: {message}");
        } else {
            tracing::error!(thread, %location, "panic (message withheld from the log)");
        }
    }));
}
