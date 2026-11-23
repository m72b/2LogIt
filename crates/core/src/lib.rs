//! Shared core of 2LogIt: application paths, configuration, logging and the
//! provider abstraction. This crate has no async runtime and no I/O beyond the
//! local filesystem.

pub mod config;
pub mod error;
pub mod logging;
pub mod paths;
pub mod provider;

pub use config::{Config, ConfigNotice, LoggingConfig};
pub use error::{Error, Result};
pub use paths::{AppPaths, redact_user_profile};
pub use provider::{
    ChannelSink, EventSink, Provider, ProviderContext, ProviderEvent, ProviderRegistry, SharedSink,
};
