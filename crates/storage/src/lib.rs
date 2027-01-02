//! Local SQLite storage for 2LogIt.
//!
//! Only the engine process opens the database; the dashboard talks to the
//! engine over IPC and never touches this crate. Inside the engine a single
//! writer thread ([`WriterHandle`]) owns the read-write connection; queries
//! use a separate [`ReadOnlyDatabase`].

pub mod books;
pub mod calendar;
pub mod cleanup;
pub mod clock;
mod db;
pub mod duplicates;
pub mod edits;
mod error;
pub mod file_imports;
pub mod game_queries;
pub mod games;
pub mod history;
pub mod imports;
pub mod letterboxd;
pub mod lists;
pub mod marks;
pub mod media_queries;
pub mod media_servers;
pub mod merges;
pub mod meta;
pub mod migrations;
pub mod music_services;
pub mod queries;
pub mod song_covers;
pub mod spans;
pub mod trakt;
pub mod writer;

pub use clock::{Clock, UtcClock};
pub use db::{
    APP_UPDATE_BACKUP_INFIX, CLEANUP_BACKUP_INFIX, Database, LOCAL_DEVICE_NAME, ReadOnlyDatabase,
    back_up_before_app_update, back_up_before_cleanup,
};
pub use error::{Error, Result};
pub use meta::AppMeta;
pub use writer::{WriterClient, WriterConfig, WriterHandle, WriterStats};
