//! Wire messages. Every message is a JSON object whose `"type"` field names
//! the variant (snake_case); the variant's fields sit beside it, e.g.
//! `{"type":"list_spans","kind":"app_foreground","limit":100,"offset":0}`.
//!
//! The data records (`SpanRecord`, `Totals`, ...) are defined in
//! `twologit_core::query` and re-exported as [`crate::model`]; their
//! field-level documentation is the reference for the dashboard.
//!
//! Version history:
//! * 1: `hello`, `ping`, `get_status`, `shutdown`.
//! * 2: read-only data inspection (`get_db_info`, `list_devices`,
//!   `list_sources`, `list_categories`, `list_subjects`, `list_spans`,
//!   `get_span`, `get_totals`) and the error codes `not_found`,
//!   `unavailable`, `response_too_large`, `internal`.
//! * 3: the first write requests and settings (Feature 3):
//!   - `{"type":"set_subject_excluded","subject_id":12,"excluded":true}`
//!     -> `{"type":"subject", ...SubjectRecord}` (the updated subject).
//!     Excluding an application also stops tracking it immediately (its
//!     open spans end with reason `user_edit`); its history is already left
//!     out of totals. `not_found` if the subject does not exist.
//!   - `{"type":"get_settings"}` -> `{"type":"settings", ...Settings}`.
//!   - `{"type":"set_settings","idle_threshold_secs":300}` -> the new
//!     `settings`. Validated (`bad_request` outside
//!     `idle_threshold_min_secs..=idle_threshold_max_secs`), written
//!     atomically to `config.toml` and applied without a restart.
//!     `internal` if the config file could not be written (e.g. the user
//!     left it invalid); nothing changes then.
//!   - the `records` (`SubjectRecord`, `Settings`) are in `twologit_core::query`.

use serde::{Deserialize, Serialize};
use twologit_core::query::{
    CategoryRecord, DbInfo, DeviceRecord, Page, Settings, SourceRecord, SpanDetail, SpanQuery,
    SpanRecord, SubjectQuery, SubjectRecord, Totals, TotalsQuery,
};

/// Bump on any incompatible change to the messages below or to the records
/// in `twologit_core::query`.
pub const PROTOCOL_VERSION: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Must be the first message on a connection.
    Hello {
        protocol_version: u32,
        client: String,
    },
    Ping,
    GetStatus,
    /// Ask the engine to shut down cleanly.
    Shutdown,

    // ---- read-only data inspection (protocol 2) ----
    /// -> [`Response::DbInfo`]
    GetDbInfo,
    /// -> [`Response::Devices`]
    ListDevices,
    /// -> [`Response::Sources`]
    ListSources,
    /// -> [`Response::Categories`]
    ListCategories,
    /// -> [`Response::Subjects`]. Fields of [`SubjectQuery`] are inline.
    ListSubjects(SubjectQuery),
    /// -> [`Response::Spans`]. Fields of [`SpanQuery`] are inline.
    ListSpans(SpanQuery),
    /// -> [`Response::Span`], or an error with [`ErrorCode::NotFound`].
    GetSpan {
        id: i64,
    },
    /// -> [`Response::Totals`]. Fields of [`TotalsQuery`] are inline.
    GetTotals(TotalsQuery),

    // ---- writes and settings (protocol 3) ----
    /// Exclude a subject from tracking and totals (or include it again).
    /// -> [`Response::Subject`], or [`ErrorCode::NotFound`].
    SetSubjectExcluded {
        subject_id: i64,
        excluded: bool,
    },
    /// -> [`Response::Settings`]
    GetSettings,
    /// Change the idle threshold (seconds). -> [`Response::Settings`], or
    /// [`ErrorCode::BadRequest`] if out of range.
    SetSettings {
        idle_threshold_secs: u32,
    },
}

/// The write / settings requests, as handed to [`crate::EngineApi::command`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    SetSubjectExcluded { subject_id: i64, excluded: bool },
    GetSettings,
    SetSettings { idle_threshold_secs: u32 },
}

impl Command {
    /// The command a request asks for, or `None` for the other requests.
    pub fn from_request(request: &Request) -> Option<Command> {
        match *request {
            Request::SetSubjectExcluded {
                subject_id,
                excluded,
            } => Some(Command::SetSubjectExcluded {
                subject_id,
                excluded,
            }),
            Request::GetSettings => Some(Command::GetSettings),
            Request::SetSettings {
                idle_threshold_secs,
            } => Some(Command::SetSettings {
                idle_threshold_secs,
            }),
            _ => None,
        }
    }
}

/// The data requests, as handed to [`crate::EngineApi::query`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataQuery {
    DbInfo,
    Devices,
    Sources,
    Categories,
    Subjects(SubjectQuery),
    Spans(SpanQuery),
    Span { id: i64 },
    Totals(TotalsQuery),
}

impl DataQuery {
    /// The data query a request asks for, or `None` for the other requests.
    pub fn from_request(request: &Request) -> Option<DataQuery> {
        Some(match request {
            Request::GetDbInfo => DataQuery::DbInfo,
            Request::ListDevices => DataQuery::Devices,
            Request::ListSources => DataQuery::Sources,
            Request::ListCategories => DataQuery::Categories,
            Request::ListSubjects(q) => DataQuery::Subjects(q.clone()),
            Request::ListSpans(q) => DataQuery::Spans(q.clone()),
            Request::GetSpan { id } => DataQuery::Span { id: *id },
            Request::GetTotals(q) => DataQuery::Totals(q.clone()),
            Request::Hello { .. }
            | Request::Ping
            | Request::GetStatus
            | Request::Shutdown
            | Request::SetSubjectExcluded { .. }
            | Request::GetSettings
            | Request::SetSettings { .. } => {
                return None;
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello {
        protocol_version: u32,
        engine_version: String,
    },
    Pong,
    Status(EngineStatus),
    ShuttingDown,
    DbInfo(DbInfo),
    Devices {
        items: Vec<DeviceRecord>,
    },
    Sources {
        items: Vec<SourceRecord>,
    },
    Categories {
        items: Vec<CategoryRecord>,
    },
    Subjects(Page<SubjectRecord>),
    Spans(Page<SpanRecord>),
    Span(Box<SpanDetail>),
    Totals(Totals),
    /// Answer to `set_subject_excluded`: the subject after the change.
    Subject(SubjectRecord),
    /// Answer to `get_settings` / `set_settings`.
    Settings(Settings),
    Error {
        code: ErrorCode,
        message: String,
        /// Set with [`ErrorCode::ProtocolMismatch`]: the protocol version the
        /// engine speaks. Omitted from the wire when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supported_version: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStatus {
    pub engine_version: String,
    pub uptime_secs: u64,
    pub pid: u32,
    pub db_schema_version: i64,
    pub provider_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    ProtocolMismatch,
    HandshakeRequired,
    /// Malformed request or invalid parameters (e.g. `limit` > 500).
    BadRequest,
    /// The requested item does not exist.
    NotFound,
    /// The data store is not available (engine starting or stopping, or a
    /// query timed out). Retrying later may succeed.
    Unavailable,
    /// The response would exceed the frame limit; ask for a smaller page.
    ResponseTooLarge,
    /// Unexpected engine-side failure (details are in the engine log).
    Internal,
}

impl Response {
    /// An error response without `supported_version`.
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Response::Error {
            code,
            message: message.into(),
            supported_version: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format_is_stable() {
        assert_eq!(
            serde_json::to_string(&Request::Ping).unwrap(),
            r#"{"type":"ping"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Hello {
                protocol_version: 1,
                client: "x".into()
            })
            .unwrap(),
            r#"{"type":"hello","protocol_version":1,"client":"x"}"#
        );
        let status = Response::Status(EngineStatus {
            engine_version: "1".into(),
            uptime_secs: 2,
            pid: 3,
            db_schema_version: 4,
            provider_count: 5,
        });
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), status);
        assert!(json.starts_with(r#"{"type":"status","engine_version":"1""#));
    }

    #[test]
    fn error_supported_version_is_optional_on_the_wire() {
        let plain = Response::Error {
            code: ErrorCode::BadRequest,
            message: "m".into(),
            supported_version: None,
        };
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"type":"error","code":"bad_request","message":"m"}"#
        );
        let parsed: Response =
            serde_json::from_str(r#"{"type":"error","code":"bad_request","message":"m"}"#).unwrap();
        assert_eq!(parsed, plain);

        let mismatch = Response::Error {
            code: ErrorCode::ProtocolMismatch,
            message: "m".into(),
            supported_version: Some(1),
        };
        let json = serde_json::to_string(&mismatch).unwrap();
        assert!(json.ends_with(r#""supported_version":1}"#), "{json}");
        assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), mismatch);
    }

    #[test]
    fn unknown_request_is_an_error() {
        assert!(serde_json::from_str::<Request>(r#"{"type":"format_c"}"#).is_err());
    }

    #[test]
    fn data_requests_use_inline_fields_and_defaults() {
        let r: Request =
            serde_json::from_str(r#"{"type":"list_spans","kind":"app_foreground","limit":5}"#)
                .unwrap();
        let Request::ListSpans(q) = &r else {
            panic!("{r:?}")
        };
        assert_eq!(q.kind, Some(twologit_core::ActivityKind::AppForeground));
        assert_eq!((q.limit, q.offset), (5, 0));
        assert_eq!(
            serde_json::to_string(&Request::GetSpan { id: 7 }).unwrap(),
            r#"{"type":"get_span","id":7}"#
        );
        let r: Request = serde_json::from_str(r#"{"type":"list_subjects"}"#).unwrap();
        assert_eq!(r, Request::ListSubjects(SubjectQuery::default()));
        let r: Request = serde_json::from_str(
            r#"{"type":"get_totals","from_ms":0,"to_ms":10,"group_by":"subject"}"#,
        )
        .unwrap();
        assert!(matches!(
            DataQuery::from_request(&r),
            Some(DataQuery::Totals(_))
        ));
        assert_eq!(DataQuery::from_request(&Request::Ping), None);
        // Unknown enum values are rejected.
        assert!(
            serde_json::from_str::<Request>(r#"{"type":"list_spans","kind":"sleeping"}"#).is_err()
        );
        assert_eq!(
            serde_json::to_string(&Response::Devices { items: vec![] }).unwrap(),
            r#"{"type":"devices","items":[]}"#
        );
    }

    #[test]
    fn write_requests_wire_format() {
        let r: Request = serde_json::from_str(
            r#"{"type":"set_subject_excluded","subject_id":12,"excluded":true}"#,
        )
        .unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::SetSubjectExcluded {
                subject_id: 12,
                excluded: true
            })
        );
        assert_eq!(DataQuery::from_request(&r), None);
        // Both fields are required and typed.
        for bad in [
            r#"{"type":"set_subject_excluded","subject_id":12}"#,
            r#"{"type":"set_subject_excluded","subject_id":"12","excluded":true}"#,
            r#"{"type":"set_settings"}"#,
            r#"{"type":"set_settings","idle_threshold_secs":-1}"#,
        ] {
            assert!(serde_json::from_str::<Request>(bad).is_err(), "{bad}");
        }
        let r: Request =
            serde_json::from_str(r#"{"type":"set_settings","idle_threshold_secs":600}"#).unwrap();
        assert_eq!(
            Command::from_request(&r),
            Some(Command::SetSettings {
                idle_threshold_secs: 600
            })
        );
        assert_eq!(
            serde_json::to_string(&Request::GetSettings).unwrap(),
            r#"{"type":"get_settings"}"#
        );
        assert_eq!(Command::from_request(&Request::Ping), None);
        let settings = Response::Settings(Settings {
            idle_threshold_secs: 300,
            idle_threshold_min_secs: 60,
            idle_threshold_max_secs: 3600,
        });
        assert_eq!(
            serde_json::to_string(&settings).unwrap(),
            r#"{"type":"settings","idle_threshold_secs":300,"idle_threshold_min_secs":60,"idle_threshold_max_secs":3600}"#
        );
    }
}
