//! The contract version a client and daemon negotiate.

use serde::{Deserialize, Serialize};

use crate::{CONTRACT_SEMVER, MIN_CLIENT_MAJOR, PROTOCOL_MAJOR};

/// Version and capability summary of the running contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractVersion {
    /// Crate semver, e.g. `0.1.0`.
    pub semver: String,
    /// Wire protocol major version.
    pub protocol_major: u32,
    /// Oldest client major version accepted by the daemon.
    pub min_client_major: u32,
    /// Optional capability names advertised by the daemon.
    pub capabilities: Vec<String>,
}

impl ContractVersion {
    /// The version of the contract compiled into this build.
    pub fn current() -> Self {
        Self {
            semver: CONTRACT_SEMVER.to_owned(),
            protocol_major: PROTOCOL_MAJOR,
            min_client_major: MIN_CLIENT_MAJOR,
            capabilities: Vec::new(),
        }
    }
}
