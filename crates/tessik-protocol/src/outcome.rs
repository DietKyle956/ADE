//! The result envelope every method returns.
//!
//! One envelope type covers every method so every surface has one decode path:
//! `ok` and `degraded` carry data, `error` carries a [`ToolError`]. Protocol
//! failures never use this type; they stay on the JSON-RPC error channel.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Stable tool error code for a known method whose Feature has not landed.
pub const NOT_IMPLEMENTED: &str = "not_implemented";

/// Stable tool error code for a call naming a Tool that is not in the catalog.
pub const UNKNOWN_TOOL: &str = "unknown_tool";

/// Stable tool error code for a call naming a Session that does not exist.
pub const UNKNOWN_SESSION: &str = "unknown_session";

/// Stable tool error code for a Session whose Workspace config is invalid.
pub const INVALID_CONFIG: &str = "invalid_config";

/// Stable tool error code for a Session whose container runtime is unusable.
pub const RUNTIME_UNAVAILABLE: &str = "runtime_unavailable";

/// Stable tool error code for a Session whose Environment could not be built.
pub const PROVISION_FAILED: &str = "provision_failed";

/// Stable tool error code for a Session whose setup command failed.
pub const SETUP_FAILED: &str = "setup_failed";

/// Stable tool error code for a Tool call whose arguments fail validation.
pub const INVALID_ARGUMENTS: &str = "invalid_arguments";

/// Stable tool error code for an `exec` command that could not run or finish.
pub const EXEC_FAILED: &str = "exec_failed";

/// Stable tool error code for a `service_restart` call naming a Service that
/// does not exist.
pub const SERVICE_NOT_FOUND: &str = "service_not_found";

/// A domain failure carried by the `error` envelope.
///
/// The code is a stable string rather than an enum so a client built against
/// an older contract can decode codes added by a newer daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolError {
    /// Stable machine-readable code, e.g. `not_implemented`.
    pub code: String,
    /// Human-readable explanation.
    pub message: String,
    /// Optional structured detail for this code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ToolError {
    /// Builds an error with a code and message and no detail.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            data: None,
        }
    }

    /// Builds an error with structured detail.
    pub fn with_data(code: impl Into<String>, message: impl Into<String>, data: Value) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            data: Some(data),
        }
    }
}

/// The single result envelope for domain outcomes.
///
/// Serializes as one of:
///
/// ```json
/// {"status":"ok","data":{...}}
/// {"status":"degraded","data":{...}}
/// {"status":"error","error":{"code":"...","message":"...","data":{...}}}
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome<T> {
    /// The call succeeded and `data` is complete.
    Ok { data: T },
    /// The call partly succeeded; `data` has the same shape as `ok`.
    Degraded { data: T },
    /// The call failed with a domain error.
    Error { error: ToolError },
}

impl<T> Outcome<T> {
    /// Wraps a complete result.
    pub fn ok(data: T) -> Self {
        Self::Ok { data }
    }

    /// Wraps a partial result.
    pub fn degraded(data: T) -> Self {
        Self::Degraded { data }
    }

    /// Wraps a domain failure.
    pub fn error(error: ToolError) -> Self {
        Self::Error { error }
    }

    /// Returns whether this envelope is a domain failure.
    ///
    /// It is the one predicate consumers share (for example MCP's `isError`
    /// mapping or a CLI exit-code policy) instead of matching the variants
    /// themselves.
    pub fn is_error(&self) -> bool {
        matches!(self, Self::Error { .. })
    }

    /// Unwraps the data of an `ok` or `degraded` envelope.
    pub fn into_data(self) -> Result<T, ToolError> {
        match self {
            Self::Ok { data } | Self::Degraded { data } => Ok(data),
            Self::Error { error } => Err(error),
        }
    }
}
