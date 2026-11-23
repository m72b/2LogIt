use std::sync::Arc;
use std::time::Instant;

use twologit_core::{
    AppPaths, EventSink, ProviderContext, ProviderEvent, ProviderRegistry, SharedSink,
};
use twologit_ipc::{EngineApi, EngineStatus, IpcError, IpcListener, IpcServer, ServerTimeouts};
use twologit_storage::Database;

use crate::error::Result;

pub struct EngineOptions {
    pub paths: AppPaths,
    /// Full pipe name, normally `twologit_ipc::pipe_name_for_current_user()`.
    pub pipe_name: String,
}

/// Feature 1 has no consumer for provider events yet; Feature 2 replaces this
/// with the activity pipeline.
struct DiscardSink;

impl EventSink for DiscardSink {
    fn emit(&self, _event: ProviderEvent) {}
}

/// Immutable facts reported over IPC. Nothing here changes after start-up, so
/// answering a status request touches no locks and no database.
struct StatusSource {
    started: Instant,
    db_schema_version: i64,
    provider_count: usize,
}

impl EngineApi for StatusSource {
    fn status(&self) -> EngineStatus {
        EngineStatus {
            engine_version: self.version(),
            uptime_secs: self.started.elapsed().as_secs(),
            pid: std::process::id(),
            db_schema_version: self.db_schema_version,
            provider_count: self.provider_count,
        }
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_owned()
    }
}

/// A started engine. Create inside a tokio runtime.
pub struct Engine {
    server: IpcServer,
    providers: ProviderRegistry,
    // Held open for the engine's lifetime; closed (and WAL checkpointed) on
    // drop after providers have stopped.
    _database: Database,
}

impl Engine {
    /// Claim the pipe, then open the database and start serving. Create
    /// inside a tokio runtime.
    pub fn start(options: EngineOptions) -> Result<Self> {
        let listener = bind_pipe(&options.pipe_name)?;
        Self::start_with_listener(options.paths, listener)
    }

    /// Start on a pipe that has already been claimed with
    /// [`IpcListener::bind`]. The binary claims the pipe before it reads the
    /// config, so a second engine stops before touching any shared state.
    pub fn start_with_listener(paths: AppPaths, listener: IpcListener) -> Result<Self> {
        let started = Instant::now();

        let database = Database::open_default(&paths)?;
        tracing::info!(schema_version = database.schema_version(), "database ready");

        // No providers exist in Feature 1; later features register them here.
        let mut providers = ProviderRegistry::new();

        let api = Arc::new(StatusSource {
            started,
            db_schema_version: database.schema_version(),
            provider_count: providers.len(),
        });
        let server = IpcServer::serve(listener, api, ServerTimeouts::default());

        let ctx = ProviderContext {
            sink: Arc::new(DiscardSink) as SharedSink,
            paths,
        };
        let running = providers.start_all(&ctx);
        tracing::info!(registered = providers.len(), running, "providers started");

        Ok(Self {
            server,
            providers,
            _database: database,
        })
    }
    /// Resolves when a client asks the engine to shut down over IPC.
    pub async fn shutdown_requested(&self) {
        self.server.shutdown_requested().await;
    }

    /// Stop providers, close the database, then release the pipe. The pipe is
    /// the real single-instance lock, so it must be held until every piece of
    /// shared state (database, WAL checkpoint) has been released; otherwise a
    /// newly starting engine could open the database while we still close it.
    pub async fn shutdown(self) {
        let Engine {
            server,
            mut providers,
            _database,
        } = self;
        providers.stop_all();
        drop(_database);
        server.stop().await;
        tracing::info!("engine stopped");
    }
}

/// Claim the engine pipe, logging clearly if another process owns it.
fn bind_pipe(pipe_name: &str) -> Result<IpcListener> {
    IpcListener::bind(pipe_name).map_err(|e| {
        if matches!(e, IpcError::PipeInUse) {
            tracing::error!("another process already owns the engine pipe; not starting");
        }
        e.into()
    })
}
