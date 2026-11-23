use serde::{Deserialize, Serialize};

/// Bump on any incompatible change to the messages below.
pub const PROTOCOL_VERSION: u32 = 1;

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
    BadRequest,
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
}
