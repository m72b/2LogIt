// No console window for the background engine in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

use twologit_core::logging::{self, LogGuard};
use twologit_core::{AppPaths, Config, ConfigNotice};
use twologit_engine::browser_host;
use twologit_engine::cli;
use twologit_engine::session_end::{self, SessionEndWatcher};
use twologit_engine::setup;
use twologit_engine::single_instance::{self, Acquired, InstanceGuard, LockScope};
use twologit_engine::tray;
use twologit_engine::{Engine, EngineError, EngineSettings};
use twologit_ipc::{Client, IpcError, IpcListener};

/// How a run that did not fail ended.
enum Outcome {
    Stopped,
    /// Another engine of this user already serves the pipe.
    AlreadyRunning,
}

fn main() -> ExitCode {
    // Started by a browser for our extension: a small relay to the running
    // engine, before (and without) any lock, log or data access.
    let browser_args: Vec<_> = std::env::args_os().skip(1).collect();
    if browser_host::is_browser_launch(&browser_args) {
        return browser_host::run();
    }
    // Started by the installer or uninstaller before it replaces or removes
    // the engine. Never becomes an engine itself.
    if let Some((flag, engines)) = browser_args.split_first()
        && *flag == *setup::STOP_FLAG
    {
        return setup::run(engines);
    }
    if browser_args
        .first()
        .is_some_and(|a| *a == *setup::BACKUP_FLAG)
    {
        return setup::back_up();
    }

    let paths = match AppPaths::resolve() {
        Ok(paths) => paths,
        Err(e) => {
            // Without paths there is no log file; stderr is all we have
            // (discarded in release builds).
            eprintln!("2logit-engine: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Kept here so it outlives every log call below; dropping it flushes.
    let mut log_guard: Option<LogGuard> = None;

    // Take the per-user lock before touching any shared state.
    let instance = match twologit_ipc::current_user_sid_string()
        .map_err(EngineError::from)
        .and_then(|sid| {
            let pipe_name = twologit_ipc::pipe_name_for_sid(&sid);
            single_instance::acquire_for_user(&sid, || verified_engine_answers(&pipe_name))
        }) {
        Ok(Acquired::First(guard)) => guard,
        Ok(Acquired::AlreadyRunning) => {
            early_logging(&paths, &mut log_guard);
            tracing::info!(
                pid = std::process::id(),
                "another 2LogIt engine is already running for this user (or its lock is \
                 inaccessible); exiting"
            );
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            early_logging(&paths, &mut log_guard);
            tracing::error!(error = %e, "engine failed");
            eprintln!("2logit-engine: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Session-end notifications (logoff / OS shutdown) for console-less runs.
    // Failures are not fatal; they are logged once logging is up.
    let mut deferred_warnings = Vec::new();
    if let Err(e) = session_end::configure_process_shutdown() {
        deferred_warnings.push(e.to_string());
    }
    let watcher = match SessionEndWatcher::start() {
        Ok(watcher) => Some(watcher),
        Err(e) => {
            deferred_warnings.push(format!(
                "logoff/shutdown notifications are unavailable: {e}"
            ));
            None
        }
    };

    let args = cli::parse_args(std::env::args_os().skip(1));
    let result = run(
        &args,
        &paths,
        &instance,
        watcher.as_ref(),
        &deferred_warnings,
        &mut log_guard,
    );

    let code = match result {
        Ok(Outcome::Stopped) => ExitCode::SUCCESS,
        Ok(Outcome::AlreadyRunning) => {
            // Detected before the configured logger was set up.
            early_logging(&paths, &mut log_guard);
            tracing::info!(
                pid = std::process::id(),
                "another 2LogIt engine is already serving this user's pipe; exiting"
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            early_logging(&paths, &mut log_guard);
            if matches!(e, EngineError::Ipc(IpcError::PipeInUse)) {
                tracing::error!(
                    "another process already owns the engine pipe and it is not an engine of \
                     this user (it failed the identity check); not starting"
                );
            } else if let EngineError::PipeUnanswered(cause) = &e {
                tracing::error!(
                    error = %cause,
                    "the engine pipe is taken but its server did not answer (an engine of this \
                     user may be starting, stopping or busy); not starting"
                );
            } else {
                tracing::error!(error = %e, "engine failed");
            }
            eprintln!("2logit-engine: {e}");
            ExitCode::FAILURE
        }
    };

    // Flush the log, then let a blocked WM_ENDSESSION return: Windows may end
    // the process as soon as it does.
    drop(log_guard);
    drop(watcher);
    drop(instance);
    code
}

/// True if a verified engine of this user answers on `pipe_name` (owner,
/// label and process checks plus the handshake all pass).
fn verified_engine_answers(pipe_name: &str) -> bool {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(Client::connect(pipe_name)).is_ok(),
        // Cannot ask: proceed, the pipe claim still prevents a second engine.
        Err(_) => false,
    }
}

/// Make sure *some* logger is installed, so outcomes before (or instead of)
/// the configured logger still reach the log file.
fn early_logging(paths: &AppPaths, slot: &mut Option<LogGuard>) {
    if slot.is_none() && !tracing::dispatcher::has_been_set() {
        *slot = logging::init_early(paths).ok();
    }
}

fn run(
    args: &cli::Args,
    paths: &AppPaths,
    instance: &InstanceGuard,
    session_end: Option<&SessionEndWatcher>,
    deferred_warnings: &[String],
    log_slot: &mut Option<LogGuard>,
) -> Result<Outcome, EngineError> {
    let pipe_name = twologit_ipc::pipe_name_for_current_user()?;

    // Single-threaded runtime: no worker threads, zero work while idle.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        // Claim the pipe before reading the config or opening the database.
        let listener = match IpcListener::bind(&pipe_name) {
            Ok(listener) => listener,
            Err(IpcError::PipeInUse) => {
                // Our own engine (e.g. one that slipped past a fallback lock)
                // answers a verified client; anything else is an impostor.
                return match Client::connect(&pipe_name).await {
                    Ok(_) => Ok(Outcome::AlreadyRunning),
                    Err(IpcError::UntrustedServer(_)) => Err(IpcError::PipeInUse.into()),
                    Err(e) => Err(EngineError::PipeUnanswered(e)),
                };
            }
            Err(e) => return Err(e.into()),
        };

        let (config, notices) = Config::load_or_init(paths)?;
        *log_slot = Some(logging::init(paths, &config.logging)?);
        logging::install_panic_hook();

        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            pid = std::process::id(),
            "engine starting"
        );
        if args.autostart {
            tracing::info!("started at Windows sign-in (--autostart)");
        }
        for arg in &args.unknown {
            tracing::warn!(argument = %arg, "ignoring unknown command-line argument");
        }
        for notice in &notices {
            if notice.is_problem() {
                tracing::warn!("config: {notice}");
            } else if let ConfigNotice::Created(_) = notice {
                tracing::info!("config: {notice}");
            }
        }
        for warning in deferred_warnings {
            tracing::warn!("{warning}");
        }
        match instance.scope() {
            LockScope::Global => {}
            LockScope::LocalFallback => tracing::warn!(
                "the per-user Global\\ instance lock is inaccessible; using a per-session lock \
                 (the pipe still prevents a second engine)"
            ),
            LockScope::LocalGlobalUnanswered => tracing::warn!(
                "the per-user Global\\ instance lock exists but no verified engine answered on \
                 the pipe (squatted name, or an engine starting or exiting); using a \
                 per-session lock and relying on the pipe claim"
            ),
        }

        let settings = EngineSettings {
            tracking: config.tracking.clone(),
            games: config.games.clone(),
            media: config.media,
            web: config.web.clone(),
            servers: Some(twologit_engine::ServersConfig {
                stremio: config.stremio,
                ..twologit_engine::ServersConfig::default()
            }),
            ..EngineSettings::default()
        };
        let engine = Engine::start_with_listener(paths.clone(), listener, settings)?;
        // Power and session notifications go to the engine while it runs.
        if let Some(watcher) = session_end {
            watcher.set_handler(Some(engine.system_event_handler()));
            // Only the real run shows the icon, never a test profile.
            if tray::allowed(std::env::var_os("TWOLOGIT_HOME").is_some()) {
                watcher.enable_tray();
            }
        }

        tokio::select! {
            () = wait_for_ctrl_c() => tracing::info!("Ctrl+C received, shutting down"),
            () = engine.shutdown_requested() => tracing::info!("IPC shutdown request received"),
            () = wait_for_session_end(session_end) => {
                tracing::info!("Windows session is ending, shutting down");
            }
            () = keep_tray_current(session_end, engine.pause_state()) => {}
            () = wait_for_tray_stop(session_end) => {
                tracing::info!("tray menu stop request received, shutting down");
            }
        }

        if let Some(watcher) = session_end {
            watcher.set_handler(None);
            watcher.disable_tray();
        }
        engine.shutdown().await;
        Ok(Outcome::Stopped)
    })
}

async fn wait_for_ctrl_c() {
    if let Err(e) = tokio::signal::ctrl_c().await {
        tracing::warn!(error = %e, "could not listen for Ctrl+C; only IPC shutdown is available");
        std::future::pending::<()>().await;
    }
}

async fn wait_for_session_end(watcher: Option<&SessionEndWatcher>) {
    match watcher {
        Some(watcher) => watcher.session_ending().await,
        None => std::future::pending().await,
    }
}

/// Updates the tray icon whenever the pause changes; never resolves.
async fn keep_tray_current(
    watcher: Option<&SessionEndWatcher>,
    mut paused: tokio::sync::watch::Receiver<Option<twologit_core::UtcMillis>>,
) {
    if let Some(watcher) = watcher {
        while paused.changed().await.is_ok() {
            watcher.refresh_tray();
        }
    }
    std::future::pending().await
}

async fn wait_for_tray_stop(watcher: Option<&SessionEndWatcher>) {
    match watcher {
        Some(watcher) => watcher.tray_stop_requested().await,
        None => std::future::pending().await,
    }
}
