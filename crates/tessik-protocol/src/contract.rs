//! The contract version a client and daemon negotiate.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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

/// Capability name advertised when the daemon can provision Environments.
///
/// A client that sees `environment` may call `session.create` and
/// `session.end`; without it, every Session lifecycle method answers
/// `not_implemented`.
pub const ENVIRONMENT_CAPABILITY: &str = "environment";

impl ContractVersion {
    /// The version of the contract compiled into this build.
    pub fn current() -> Self {
        Self {
            semver: CONTRACT_SEMVER.to_owned(),
            protocol_major: PROTOCOL_MAJOR,
            min_client_major: MIN_CLIENT_MAJOR,
            capabilities: vec![ENVIRONMENT_CAPABILITY.to_owned()],
        }
    }

    /// Returns whether a client speaking `client_protocol_major` is accepted.
    ///
    /// Compatible means `min_client_major <= client_protocol_major <=
    /// protocol_major`, so neither too-old nor too-new clients negotiate.
    pub fn accepts_client_major(&self, client_protocol_major: u32) -> bool {
        (self.min_client_major..=self.protocol_major).contains(&client_protocol_major)
    }

    /// The data a `version_mismatch` protocol error carries.
    ///
    /// The daemon's own version travels here so a refused client knows which
    /// side to upgrade.
    pub fn mismatch_data(&self) -> Value {
        json!({
            "semver": self.semver,
            "protocol_major": self.protocol_major,
            "min_client_major": self.min_client_major,
        })
    }
}

/// Parameters of the `contract.version` negotiation call.
///
/// The field is required: a client must name the protocol major it speaks, so
/// a handshake with no version cannot be mistaken for a compatible one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractVersionParams {
    /// Protocol major version the client speaks.
    pub client_protocol_major: u32,
}

impl ContractVersionParams {
    /// Builds the params for a client speaking `client_protocol_major`.
    pub fn new(client_protocol_major: u32) -> Self {
        Self {
            client_protocol_major,
        }
    }
}
