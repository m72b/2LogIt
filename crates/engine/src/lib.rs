//! The 2LogIt background engine as a library, so it can be driven by tests.
//! The `2logit-engine` binary in `main.rs` is a thin wrapper.

pub mod apps;
pub mod browser_host;
mod cleanup;
pub mod cli;
pub mod clock;
mod engine;
mod error;
pub mod games;
pub mod imports;
pub mod media;
pub mod music;
mod reader;
pub mod servers;
pub mod session_end;
pub mod setup;
pub mod single_instance;
pub mod tray;

pub use engine::{Engine, EngineOptions, EngineSettings, GameLobbyDb};
pub use error::{EngineError, Result};
pub use media::{FakeSessions, MediaBackend};
pub use music::MusicConfig;
pub use servers::ServersConfig;
