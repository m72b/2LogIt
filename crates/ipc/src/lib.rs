//! Engine <-> dashboard protocol.
//!
//! * Transport: a Windows named pipe, one per user:
//!   `\\.\pipe\2LogIt.engine.<user SID>`. The pipe is created with a DACL that
//!   grants access only to that user and SYSTEM and rejects remote clients.
//! * Squatting: the name is predictable and the pipe namespace is
//!   machine-wide, so another local user *can* create it first (for example
//!   while the engine is not running). Two defences cover the two sides:
//!   - the server creates its first instance with
//!     `FILE_FLAG_FIRST_PIPE_INSTANCE`, so it never joins a pipe someone else
//!     created; it fails with [`IpcError::PipeInUse`] instead (the engine
//!     then refuses to start, which is a denial of service but nothing worse);
//!   - the client checks, before sending anything, that the pipe object is
//!     owned by the current user and labelled at least Medium integrity
//!     (the server sets `O:<user SID>` and `S:(ML;;NW;;;ME)`), and, where the
//!     server process token is readable, that it runs as the current user
//!     at Medium or above; otherwise it fails closed with
//!     [`IpcError::UntrustedServer`] (details in `security.rs`).
//! * Framing: `u32` little-endian payload length, then that many bytes of
//!   JSON. Frames larger than [`MAX_FRAME_LEN`] are rejected before any
//!   allocation. Idle connections, stalled frames and clients that stop
//!   reading responses are disconnected by the server (see
//!   [`ServerTimeouts`]).
//! * Versioning: the client must open with `Hello { protocol_version }`; the
//!   server refuses mismatching versions (reporting the version it speaks)
//!   and the client checks the version in the server's `Hello`.
//! * Data inspection (protocol 2): read-only, paginated requests over the
//!   activity database. See [`Request`], [`Response`] and the records in
//!   [`model`].
//! * Writes and settings (protocol 3): `set_subject_excluded`,
//!   `get_settings`, `set_settings` (see [`Request`] and `protocol.rs`).

mod client;
mod error;
pub mod frame;
mod protocol;
mod security;
mod server;

pub use client::{Client, shut_down_any_version};
pub use error::{IpcError, Result};
pub use frame::MAX_FRAME_LEN;
pub use protocol::{
    Command, DataQuery, EngineStatus, ErrorCode, ImportCommand, MAX_PAUSE_MINUTES,
    MediaServerCommand, MusicServiceCommand, PROTOCOL_VERSION, Request, Response,
};
pub use security::{current_user_sid_string, pipe_name_for_current_user, pipe_name_for_sid};
pub use server::{EngineApi, IpcListener, IpcServer, QueryFuture, ServerTimeouts};

pub use twologit_core::{AppPaths, web};

/// The data records and enums used by the inspection requests, so clients
/// (the dashboard) need no direct dependency on `twologit-core`.
pub mod model {
    pub use twologit_core::activity::{
        ActivityKind, Confidence, DeviceKind, EndReason, SourceKind, SpanStatus, SubjectKind,
        TrackingMethod, TzOffsetMin, UtcMillis,
    };
    pub use twologit_core::query::*;
    pub use twologit_core::secret::SecretString;
}
