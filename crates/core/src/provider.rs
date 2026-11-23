//! Provider abstraction. A *provider* is a source of activity events (window
//! tracking, media, games, imports, ...). Providers describe what they see
//! with [`ProviderEvent`]s; a single database writer turns them into rows.

use std::sync::Arc;
use std::sync::mpsc;

use crate::activity::{
    ActivityKind, Confidence, DeviceHint, EndReason, SourceId, SourceKind, SpanKey, SubjectRef,
    TrackingMethod, TzOffsetMin, UtcMillis,
};
use crate::error::{Error, Result};
use crate::metadata::ProviderMetadata;
use crate::paths::AppPaths;

/// What a provider reports. Live providers use `RegisterSource` once, then
/// `SpanStarted` / `SpanHeartbeat` / `SpanEnded` with a [`SpanKey`] they
/// choose; importers send complete spans with `SpanImported`.
///
/// Events are applied in the order they were emitted. An invalid event is
/// logged and skipped; it never stops the writer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProviderEvent {
    /// Create or update the provider's row in `sources`. Must precede the
    /// provider's first span event.
    RegisterSource {
        id: SourceId,
        kind: SourceKind,
        display_name: String,
    },
    /// Something started. The span stays open until `SpanEnded`, the engine
    /// stops (end reason `shutdown`) or the engine dies (closed at its last
    /// checkpoint on the next start, status `recovered`).
    SpanStarted(SpanStart),
    /// The activity is still going on at `at_ms` (optional: the writer also
    /// checkpoints every open span about once a minute).
    SpanHeartbeat { key: SpanKey, at_ms: UtcMillis },
    /// The activity ended at `at_ms`.
    SpanEnded {
        key: SpanKey,
        at_ms: UtcMillis,
        tz_offset_min: TzOffsetMin,
        reason: EndReason,
    },
    /// A complete span from an external history. Idempotent per
    /// `(source, external_id)`: importing the same item again is ignored.
    SpanImported(ImportedSpan),
}

/// Payload of [`ProviderEvent::SpanStarted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanStart {
    /// The provider's handle for this span; reused by heartbeat/end events.
    pub key: SpanKey,
    pub subject: SubjectRef,
    pub kind: ActivityKind,
    pub at_ms: UtcMillis,
    pub tz_offset_min: TzOffsetMin,
    pub tracking: TrackingMethod,
    pub confidence: Confidence,
    /// An open span of the same provider this one belongs to (e.g. a
    /// `web_active` span inside the browser's `app_foreground` span).
    pub parent: Option<SpanKey>,
    pub metadata: Option<ProviderMetadata>,
}

impl SpanStart {
    /// An observed span with exact confidence and no parent or metadata.
    pub fn observed(
        key: SpanKey,
        subject: SubjectRef,
        kind: ActivityKind,
        at_ms: UtcMillis,
        tz_offset_min: TzOffsetMin,
    ) -> Self {
        Self {
            key,
            subject,
            kind,
            at_ms,
            tz_offset_min,
            tracking: TrackingMethod::Observed,
            confidence: Confidence::Exact,
            parent: None,
            metadata: None,
        }
    }
}

/// Payload of [`ProviderEvent::SpanImported`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedSpan {
    pub source: SourceId,
    /// The service's id for this item; makes re-imports idempotent.
    pub external_id: String,
    pub subject: SubjectRef,
    pub kind: ActivityKind,
    pub start_ms: UtcMillis,
    pub end_ms: UtcMillis,
    pub start_tz_offset_min: TzOffsetMin,
    pub end_tz_offset_min: TzOffsetMin,
    /// `imported_exact`, `imported_estimated` or `manual`.
    pub tracking: TrackingMethod,
    pub confidence: Confidence,
    pub device: DeviceHint,
    pub metadata: Option<ProviderMetadata>,
}

/// Where providers send events. Implementations must be cheap and
/// non-blocking; providers call this from their own threads/tasks.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: ProviderEvent);
}

pub type SharedSink = Arc<dyn EventSink>;

/// [`EventSink`] backed by a std channel. The receiving end is handed to
/// whoever consumes events (Feature 2).
pub struct ChannelSink(mpsc::Sender<ProviderEvent>);

impl ChannelSink {
    pub fn new() -> (Self, mpsc::Receiver<ProviderEvent>) {
        let (tx, rx) = mpsc::channel();
        (Self(tx), rx)
    }
}

impl EventSink for ChannelSink {
    fn emit(&self, event: ProviderEvent) {
        // Receiver gone means the engine is shutting down; dropping is fine.
        let _ = self.0.send(event);
    }
}

/// Everything a provider gets when started.
#[derive(Clone)]
pub struct ProviderContext {
    pub sink: SharedSink,
    pub paths: AppPaths,
}

/// A source of activity events.
///
/// `start` must return promptly (spawn a thread/task for long-running work)
/// and must not busy-loop: providers should block on OS notifications.
pub trait Provider: Send {
    /// Stable machine id, e.g. `"windows.apps"`. Used in logs and storage.
    fn id(&self) -> &'static str;
    /// Human-readable name for the UI.
    fn display_name(&self) -> &str;
    fn start(&mut self, ctx: ProviderContext) -> Result<()>;
    /// Stop and release all resources. Must be idempotent.
    fn stop(&mut self) -> Result<()>;
}

/// Owns the set of providers and their lifecycle.
#[derive(Default)]
pub struct ProviderRegistry {
    providers: Vec<Box<dyn Provider>>,
    running: Vec<bool>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, provider: Box<dyn Provider>) -> Result<()> {
        if self.providers.iter().any(|p| p.id() == provider.id()) {
            return Err(Error::DuplicateProvider(provider.id().to_owned()));
        }
        self.providers.push(provider);
        self.running.push(false);
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.providers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    pub fn ids(&self) -> Vec<&'static str> {
        self.providers.iter().map(|p| p.id()).collect()
    }

    /// Start every provider. A failing provider is logged and skipped; it
    /// never prevents the others (or the engine) from running. Returns the
    /// number started.
    pub fn start_all(&mut self, ctx: &ProviderContext) -> usize {
        let mut started = 0;
        for (provider, running) in self.providers.iter_mut().zip(self.running.iter_mut()) {
            if *running {
                continue;
            }
            match provider.start(ctx.clone()) {
                Ok(()) => {
                    *running = true;
                    started += 1;
                    tracing::info!(provider = provider.id(), "provider started");
                }
                Err(e) => {
                    tracing::error!(provider = provider.id(), error = %e, "provider failed to start");
                }
            }
        }
        started
    }

    /// Stop running providers in reverse start order; errors are logged.
    pub fn stop_all(&mut self) {
        for (provider, running) in self.providers.iter_mut().zip(self.running.iter_mut()).rev() {
            if !*running {
                continue;
            }
            if let Err(e) = provider.stop() {
                tracing::error!(provider = provider.id(), error = %e, "provider failed to stop cleanly");
            } else {
                tracing::info!(provider = provider.id(), "provider stopped");
            }
            *running = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Dummy {
        id: &'static str,
        fail_start: bool,
        log: Arc<std::sync::Mutex<Vec<String>>>,
        starts: Arc<AtomicUsize>,
    }

    impl Provider for Dummy {
        fn id(&self) -> &'static str {
            self.id
        }
        fn display_name(&self) -> &str {
            "Dummy"
        }
        fn start(&mut self, ctx: ProviderContext) -> Result<()> {
            if self.fail_start {
                return Err(Error::Provider {
                    id: self.id.into(),
                    message: "boom".into(),
                });
            }
            self.starts.fetch_add(1, Ordering::SeqCst);
            ctx.sink.emit(ProviderEvent::RegisterSource {
                id: SourceId::new(self.id).unwrap(),
                kind: SourceKind::LocalObserver,
                display_name: "Dummy".into(),
            });
            self.log.lock().unwrap().push(format!("start {}", self.id));
            Ok(())
        }
        fn stop(&mut self) -> Result<()> {
            self.log.lock().unwrap().push(format!("stop {}", self.id));
            Ok(())
        }
    }

    fn dummy(id: &'static str, fail: bool, log: &Arc<std::sync::Mutex<Vec<String>>>) -> Box<Dummy> {
        Box::new(Dummy {
            id,
            fail_start: fail,
            log: log.clone(),
            starts: Arc::new(AtomicUsize::new(0)),
        })
    }

    #[test]
    fn empty_registry() {
        let mut r = ProviderRegistry::new();
        assert!(r.is_empty());
        let (sink, _rx) = ChannelSink::new();
        let ctx = ProviderContext {
            sink: Arc::new(sink),
            paths: AppPaths::under_root("x"),
        };
        assert_eq!(r.start_all(&ctx), 0);
        r.stop_all();
    }

    #[test]
    fn lifecycle_and_failure_isolation() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut r = ProviderRegistry::new();
        r.register(dummy("a", false, &log)).unwrap();
        r.register(dummy("bad", true, &log)).unwrap();
        r.register(dummy("b", false, &log)).unwrap();
        assert!(matches!(
            r.register(dummy("a", false, &log)),
            Err(Error::DuplicateProvider(_))
        ));
        assert_eq!(r.len(), 3);

        let (sink, rx) = ChannelSink::new();
        let ctx = ProviderContext {
            sink: Arc::new(sink),
            paths: AppPaths::under_root("x"),
        };
        assert_eq!(r.start_all(&ctx), 2);
        assert_eq!(rx.try_iter().count(), 2);
        r.stop_all();
        r.stop_all(); // idempotent: nothing left running
        assert_eq!(
            *log.lock().unwrap(),
            ["start a", "start b", "stop b", "stop a"]
        );
    }
}
