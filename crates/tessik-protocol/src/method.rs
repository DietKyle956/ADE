//! Request method names.

use std::fmt;
use std::str::FromStr;

/// Every method the daemon dispatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    ContractVersion,
    SessionCreate,
    SessionGet,
    SessionEnd,
    ToolsList,
    ToolsCall,
    ArtifactGet,
    HistorySessions,
    HistoryEvents,
    SnapshotList,
    SnapshotDiff,
    SnapshotRestore,
    PolicyGet,
    PolicyAllow,
    PolicyRevoke,
    Gc,
}

impl Method {
    /// The stable dotted name used on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Method::ContractVersion => "contract.version",
            Method::SessionCreate => "session.create",
            Method::SessionGet => "session.get",
            Method::SessionEnd => "session.end",
            Method::ToolsList => "tools.list",
            Method::ToolsCall => "tools.call",
            Method::ArtifactGet => "artifact.get",
            Method::HistorySessions => "history.sessions",
            Method::HistoryEvents => "history.events",
            Method::SnapshotList => "snapshot.list",
            Method::SnapshotDiff => "snapshot.diff",
            Method::SnapshotRestore => "snapshot.restore",
            Method::PolicyGet => "policy.get",
            Method::PolicyAllow => "policy.allow",
            Method::PolicyRevoke => "policy.revoke",
            Method::Gc => "gc",
        }
    }

    /// Parses a wire method name.
    pub fn from_name(name: &str) -> Option<Self> {
        ALL_METHODS
            .iter()
            .copied()
            .find(|method| method.as_str() == name)
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Method {
    type Err = UnknownMethod;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::from_name(name).ok_or(UnknownMethod)
    }
}

/// Returned when a name does not match any known method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownMethod;

impl fmt::Display for UnknownMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unknown method")
    }
}

impl std::error::Error for UnknownMethod {}

/// Every method, in declaration order.
pub const ALL_METHODS: [Method; 16] = [
    Method::ContractVersion,
    Method::SessionCreate,
    Method::SessionGet,
    Method::SessionEnd,
    Method::ToolsList,
    Method::ToolsCall,
    Method::ArtifactGet,
    Method::HistorySessions,
    Method::HistoryEvents,
    Method::SnapshotList,
    Method::SnapshotDiff,
    Method::SnapshotRestore,
    Method::PolicyGet,
    Method::PolicyAllow,
    Method::PolicyRevoke,
    Method::Gc,
];
