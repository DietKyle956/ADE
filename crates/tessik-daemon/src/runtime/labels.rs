//! Container labels owned by Tessik.
//!
//! Labels are a sorted key/value map so argv rendering is deterministic.
//! Every create operation additionally stamps [`MANAGED_LABEL`], letting
//! teardown and reconciliation recognize containers, networks, and volumes
//! that belong to Tessik.

use std::collections::BTreeMap;

/// Label marking a resource as owned by Tessik.
pub const MANAGED_LABEL: &str = "dev.tessik.managed";
/// Value stamped on [`MANAGED_LABEL`].
pub const MANAGED_VALUE: &str = "true";
/// Label naming the Session that owns a resource.
pub const SESSION_LABEL: &str = "dev.tessik.session";
/// Label naming the workspace a resource belongs to.
pub const WORKSPACE_LABEL: &str = "dev.tessik.workspace";
/// Label naming the configured service a container runs.
pub const SERVICE_LABEL: &str = "dev.tessik.service";
/// Label naming a service's role.
pub const ROLE_LABEL: &str = "dev.tessik.role";

/// An ordered set of container labels.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Labels(BTreeMap<String, String>);

impl Labels {
    /// Creates an empty label set.
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    /// Inserts or replaces one label.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.0.insert(key.into(), value.into());
    }

    /// Returns the value of `key`, if present.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    /// Iterates labels in ascending key order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
    }

    /// Reports whether no labels are set.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<(String, String)> for Labels {
    fn from_iter<T: IntoIterator<Item = (String, String)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}
