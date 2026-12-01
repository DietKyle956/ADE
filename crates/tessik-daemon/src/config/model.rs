//! The typed model of `tessik.toml`.
//!
//! Every level denies unknown fields, so a typo is a load failure rather than
//! a silently ignored setting.

use std::collections::BTreeMap;

use serde::Deserialize;

/// Pinned base image for the app service.
///
/// Node 22 plus Chromium (Node 22.12.0), pinned by the Linux amd64 manifest
/// digest so a workspace never resolves a moving tag.
pub const APP_IMAGE: &str = "ghcr.io/puppeteer/puppeteer:23.11.1@sha256:6a74444753c00dd2420b241d13d653fff9762b31033d6f7f3eb94fc059fb55ca";

/// Absolute container path the workspace is mounted at.
pub const WORKSPACE_MOUNT: &str = "/workspace";

/// A validated workspace configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    /// One-time workspace preparation.
    pub setup: Setup,
    /// URL the app service serves.
    pub app_url: String,
    /// Services the workspace runs.
    pub services: Vec<ServiceConfig>,
}

/// One-time workspace preparation: a command plus the state a re-run may reuse.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    /// Command, as argv, that prepares the workspace.
    pub command: Vec<String>,
    /// Directory the command runs in.
    #[serde(default = "default_working_dir")]
    pub working_dir: String,
    /// Lockfiles whose change forces a re-run.
    #[serde(default)]
    pub lockfiles: Vec<String>,
    /// Directories cached across runs.
    #[serde(default)]
    pub cache_dirs: Vec<String>,
}

/// Returns the default working directory for setup commands.
fn default_working_dir() -> String {
    WORKSPACE_MOUNT.to_owned()
}

/// The role a service plays in the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceRole {
    /// The service under development.
    App,
    /// A dependency the app needs.
    Backing,
}

/// One service the workspace runs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    /// Unique service name.
    pub name: String,
    /// Role the service plays.
    pub role: ServiceRole,
    /// Image to run; defaults to the app image for the app service.
    #[serde(default)]
    pub image: Option<String>,
    /// Command, as argv, that starts the service.
    #[serde(default)]
    pub command: Vec<String>,
    /// Container ports the service exposes.
    #[serde(default)]
    pub ports: Vec<u16>,
    /// Environment variables passed to the service.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Names of services that must start first.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// How the service reports readiness.
    #[serde(default)]
    pub readiness: Option<Readiness>,
    /// Liveness probing for the service.
    #[serde(default)]
    pub health: Option<Health>,
}

/// Readiness signals; kinds may be combined, but at least one must be set.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Readiness {
    /// TCP port that must accept connections.
    #[serde(default)]
    pub tcp_port: Option<u16>,
    /// HTTP path that must answer successfully.
    #[serde(default)]
    pub http_path: Option<String>,
    /// Log line that must appear.
    #[serde(default)]
    pub log_pattern: Option<String>,
}

/// Periodic liveness probing for a service.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Health {
    /// Seconds between probes.
    #[serde(default = "default_health_interval")]
    pub interval_seconds: u64,
    /// HTTP path polled for liveness.
    #[serde(default)]
    pub http_path: Option<String>,
}

/// Returns the default health probe interval.
fn default_health_interval() -> u64 {
    5
}
