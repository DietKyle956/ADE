//! Session identity.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A unique session identifier carried on the wire as a bare UUID string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(uuid::Uuid);

impl SessionId {
    /// Generates a fresh random identifier.
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    pub fn as_uuid(&self) -> &uuid::Uuid {
        &self.0
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for SessionId {
    type Err = uuid::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Ok(Self(uuid::Uuid::from_str(text)?))
    }
}

/// Largest inline log tail, in bytes, a Session result carries per Service.
///
/// A tail longer than this is cut to its final [`LOG_TAIL_LIMIT`] bytes and
/// prefixed with an explicit truncation marker, so a caller can tell a short
/// log from a clipped one.
pub const LOG_TAIL_LIMIT: usize = 4096;

/// Params of `session.create`.
///
/// `workspace` is the absolute path of the Workspace directory holding
/// `tessik.toml`; `name` is an optional label carried back on every result for
/// this Session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCreateParams {
    /// Absolute path of the Workspace to run.
    pub workspace: String,
    /// Optional human-readable Session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Params of `session.end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionEndParams {
    /// Session to end.
    pub session_id: SessionId,
}

/// The state a Session as a whole is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// Every Service is ready.
    Ready,
    /// The readiness deadline expired with at least one Service not ready.
    Degraded,
    /// The Session was ended and its resources removed.
    Ended,
}

/// The state one Service is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    /// Created and starting, or started but not yet ready.
    Starting,
    /// The readiness probe succeeded.
    Ready,
    /// Provisioning or setup failed for this Service.
    Failed,
    /// The container has exited.
    Exited,
}

/// The role a Service plays, mirrored on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceRole {
    /// The Service under development.
    App,
    /// A dependency the app needs.
    Backing,
}

/// One Service's status inside a Session result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    /// Declared Service name.
    pub name: String,
    /// Role the Service plays.
    pub role: ServiceRole,
    /// Observed Service state.
    pub state: ServiceState,
    /// Loopback endpoint the Service published, when it published a port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Times the supervisor restarted this Service.
    pub restart_count: u32,
    /// Last failure observed for this Service, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Bounded tail of this Service's captured log.
    pub log_tail: String,
}

/// The data every Session lifecycle result carries.
///
/// `workspace` and `name` are optional because ending an unknown Session id
/// still answers `ok`, and such a result has no Workspace to report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionData {
    /// Opaque Session identifier.
    pub session_id: SessionId,
    /// Absolute Workspace path, when the Session exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Optional Session label, when the Session exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// State of the Session as a whole.
    pub state: SessionState,
    /// One entry per declared Service, in declaration order.
    pub services: Vec<ServiceStatus>,
}
