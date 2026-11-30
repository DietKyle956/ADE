//! JSON-RPC 2.0 message shapes used on the wire.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::ErrorCode;
use crate::method::Method;

/// The only JSON-RPC version this protocol speaks.
pub const JSONRPC_VERSION: &str = "2.0";

fn jsonrpc_version() -> String {
    JSONRPC_VERSION.to_owned()
}

fn empty_object() -> Value {
    Value::Object(serde_json::Map::new())
}

/// A client-to-daemon request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    #[serde(default = "jsonrpc_version")]
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    #[serde(default = "empty_object")]
    pub params: Value,
}

impl Request {
    pub fn new(id: u64, method: Method, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            method: method.as_str().to_owned(),
            params,
        }
    }
}

/// A daemon-to-client response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    #[serde(default = "jsonrpc_version")]
    pub jsonrpc: String,
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
}

impl Response {
    pub fn success(id: u64, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Option<u64>, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(ErrorObject {
                code: code.wire_code(),
                message: message.into(),
                data: json!({ "code": code.as_str() }),
            }),
        }
    }

    /// Builds an error response whose `data` carries the stable code plus
    /// `data`.
    ///
    /// The stable code always wins over a `code` member supplied by `data`, so
    /// a caller cannot accidentally mislabel an error.
    pub fn error_with_data(
        id: Option<u64>,
        code: ErrorCode,
        message: impl Into<String>,
        data: Value,
    ) -> Self {
        let mut data = match data {
            Value::Object(map) => map,
            other => {
                let mut map = serde_json::Map::new();
                map.insert("detail".to_owned(), other);
                map
            }
        };
        data.insert("code".to_owned(), Value::String(code.as_str().to_owned()));
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(ErrorObject {
                code: code.wire_code(),
                message: message.into(),
                data: Value::Object(data),
            }),
        }
    }

    pub fn parse_error(message: impl Into<String>) -> Self {
        Self::error(None, ErrorCode::ParseError, message)
    }
}

/// The error member of a failed response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Value,
}
