//! Error codes and the protocol error type.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Stable error identifiers shared by the wire protocol and the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    ParseError,
    InvalidRequest,
    UnknownMethod,
    InvalidParams,
    FrameTooLarge,
    VersionMismatch,
    Internal,
    DaemonUnavailable,
    Timeout,
    Io,
}

impl ErrorCode {
    /// The stable string form written into `error.data.code`.
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorCode::ParseError => "parse_error",
            ErrorCode::InvalidRequest => "invalid_request",
            ErrorCode::UnknownMethod => "unknown_method",
            ErrorCode::InvalidParams => "invalid_params",
            ErrorCode::FrameTooLarge => "frame_too_large",
            ErrorCode::VersionMismatch => "version_mismatch",
            ErrorCode::Internal => "internal",
            ErrorCode::DaemonUnavailable => "daemon_unavailable",
            ErrorCode::Timeout => "timeout",
            ErrorCode::Io => "io",
        }
    }

    /// The numeric JSON-RPC code carried on the wire.
    pub const fn wire_code(self) -> i64 {
        match self {
            ErrorCode::ParseError => -32700,
            ErrorCode::InvalidRequest => -32600,
            ErrorCode::UnknownMethod => -32601,
            ErrorCode::InvalidParams => -32602,
            ErrorCode::Internal => -32603,
            ErrorCode::FrameTooLarge => -32001,
            ErrorCode::VersionMismatch => -32002,
            ErrorCode::Io => -32003,
            ErrorCode::Timeout => -32004,
            ErrorCode::DaemonUnavailable => -32005,
        }
    }

    /// Maps a wire code back to its stable identifier.
    pub const fn from_wire_code(code: i64) -> Option<Self> {
        match code {
            -32700 => Some(ErrorCode::ParseError),
            -32600 => Some(ErrorCode::InvalidRequest),
            -32601 => Some(ErrorCode::UnknownMethod),
            -32602 => Some(ErrorCode::InvalidParams),
            -32603 => Some(ErrorCode::Internal),
            -32001 => Some(ErrorCode::FrameTooLarge),
            -32002 => Some(ErrorCode::VersionMismatch),
            -32003 => Some(ErrorCode::Io),
            -32004 => Some(ErrorCode::Timeout),
            -32005 => Some(ErrorCode::DaemonUnavailable),
            _ => None,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ErrorCode {
    type Err = ();

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        ALL_ERROR_CODES
            .iter()
            .copied()
            .find(|code| code.as_str() == name)
            .ok_or(())
    }
}

impl Serialize for ErrorCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ErrorCode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        match name.parse() {
            Ok(code) => Ok(code),
            Err(()) => Err(serde::de::Error::custom(format!(
                "unknown error code: {name}"
            ))),
        }
    }
}

/// Every error code, in declaration order.
pub const ALL_ERROR_CODES: [ErrorCode; 10] = [
    ErrorCode::ParseError,
    ErrorCode::InvalidRequest,
    ErrorCode::UnknownMethod,
    ErrorCode::InvalidParams,
    ErrorCode::FrameTooLarge,
    ErrorCode::VersionMismatch,
    ErrorCode::Internal,
    ErrorCode::DaemonUnavailable,
    ErrorCode::Timeout,
    ErrorCode::Io,
];

/// A protocol failure with a stable code, human message, and optional detail.
#[derive(Debug, Clone, PartialEq)]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
    pub data: Option<serde_json::Value>,
}

impl ProtocolError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(code: ErrorCode, message: impl Into<String>, data: serde_json::Value) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(data),
        }
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ProtocolError {}
