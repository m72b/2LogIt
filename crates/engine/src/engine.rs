use std::sync::Arc;
use std::time::Instant;

use twologit_core::{AppPaths, ProviderContext, ProviderRegistry, SharedSink};
use twologit_ipc::{
    DataQuery, EngineApi, EngineStatus, IpcError, IpcListener, IpcServer, QueryFuture,
    ServerTimeouts,
};
use twologit_storage::{Clock, Database, WriterConfig, WriterHandle, WriterStats};

use crate::clock::SystemClock;
use crate::error::{EngineError, Result};
use crate::reader::Reader;

pub struct EngineOptions {
    pub paths: AppPaths,
    /// Full pipe name, normally `twologit_ipc::pipe_name_for_current_user()`.
    pub pipe_name: String,
}

/// What the IPC server asks the engine. Status facts are immutable after
/// start-up (no locks, no database); data queries go to the reader thread.
struct EngineService {
    started: Instant,
    db_schema_version: i64,
    provider_count: usize,
    reader: Arc<Reader>,
}

impl EngineApi for EngineService {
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

    fn query(&self, query: DataQuery) -> QueryFuture {
        self.reader.query(query)
    }
}

/// A started engine. Create inside a tokio runtime.
pub struct Engine {
    server: IpcServer,
    providers: ProviderRegistry,
    /// Single database writer; owns the read-write connection.
    writer: WriterHandle,
    /// Read-only connection for IPC queries.
    reader: Arc<Reader>,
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
        let db_schema_version = database.schema_version();
        let db_path = database.path().to_path_buf();
        tracing::info!(schema_version = db_schema_version, "database ready");

        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        // Runs crash recovery before the writer thread starts.
        let writer = WriterHandle::start(database, clock.clone(), WriterConfig::default())?;
        let reader = Reader::start(db_path, clock).map_err(EngineError::Thread)?;

        // No providers exist yet; Feature 3 registers them here.
        let mut providers = ProviderRegistry::new();

        let api = Arc::new(EngineService {
            started,
            db_schema_version,
            provider_count: providers.len(),
            reader: reader.clone(),
        });
        let server = IpcServer::serve(listener, api, ServerTimeouts::default());

        let ctx = ProviderContext {
            sink: writer.sink(),
            paths,
        };
        let running = providers.start_all(&ctx);
        tracing::info!(registered = providers.len(), running, "providers started");

        Ok(Self {
            server,
            providers,
            writer,
            reader,
        })
    }

    /// The sink providers emit activity events into (also for tests and
    /// importers started outside the registry).
    pub fn event_sink(&self) -> SharedSink {
        self.writer.sink()
    }

    /// The database writer, e.g. to flush or to close all open spans on
    /// sleep (Feature 3/10).
    pub fn writer(&self) -> &WriterHandle {
        &self.writer
    }
    /// Resolves when a client asks the engine to shut down over IPC.
    pub async fn shutdown_requested(&self) {
        self.server.shutdown_requested().await;
    }

    /// Stop providers, close the database, then release the pipe. The pipe is
    /// the real single-instance lock, so it must be held until every piece of
    /// shared state (database, WAL checkpoint) has been released; otherwise a
    /// newly starting engine could open the database while we still close it.
    ///
    /// Order: providers stop (no new events) -> the reader closes its
    /// connection (IPC data queries now answer `unavailable`) -> the writer
    /// applies every queued event, closes open spans with end reason
    /// `shutdown`, commits and closes the database (last connection, so the
    /// WAL is checkpointed) -> the pipe is released. The writer step blocks
    /// this thread briefly (normally milliseconds).
    pub async fn shutdown(self) -> WriterStats {
        let Engine {
            server,
            mut providers,
            writer,
            reader,
        } = self;
        providers.stop_all();
        reader.stop();
        let stats = writer.shutdown();
        tracing::info!(
            events = stats.events_applied,
            rejected = stats.events_rejected,
            dropped = stats.events_dropped,
            closed_spans = stats.closed_at_shutdown,
            "database writer stopped"
        );
        server.stop().await;
        tracing::info!("engine stopped");
        stats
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
