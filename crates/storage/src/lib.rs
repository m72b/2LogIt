//! Local SQLite storage for 2LogIt.
//!
//! Only the engine process opens the database; the dashboard talks to the
//! engine over IPC and never touches this crate.

mod db;
mod error;
pub mod meta;
pub mod migrations;

pub use db::Database;
pub use error::{Error, Result};
pub use meta::AppMeta;
