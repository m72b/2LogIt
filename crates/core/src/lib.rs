//! Shared core of 2LogIt: application paths, configuration, logging, the
//! activity data model and the provider abstraction. This crate has no async
//! runtime and no I/O beyond the local filesystem.

pub mod activity;
pub mod config;
pub mod cover;
pub mod error;
pub mod logging;
pub mod media_name;
pub mod metadata;
pub mod paths;
pub mod provider;
pub mod query;
pub mod secret;
pub mod web;

pub use activity::{
    ActivityKind, Confidence, DeviceHint, DeviceKind, EndReason, SourceId, SourceKind, SpanKey,
    SpanStatus, SubjectKind, SubjectRef, TrackingMethod, TzOffsetMin, UtcMillis, ValidationError,
};
pub use config::{Config, ConfigNotice, GameSource, GamesConfig, LoggingConfig, TrackingConfig};
pub use error::{Error, Result};
pub use metadata::{MetaKey, MetaValue, ProviderMetadata};
pub use paths::{AppPaths, redact_user_profile};
pub use provider::{
    ChannelSink, EventSink, ImportedSpan, Provider, ProviderContext, ProviderEvent,
    ProviderRegistry, SharedSink, SpanStart,
};
