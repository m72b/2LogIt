//! The 2LogIt background engine as a library, so it can be driven by tests.
//! The `2logit-engine` binary in `main.rs` is a thin wrapper.

pub mod apps;
pub mod cli;
pub mod clock;
mod engine;
mod error;
mod reader;
pub mod session_end;
pub mod single_instance;

pub use engine::{Engine, EngineOptions, EngineSettings};
pub use error::{EngineError, Result};
