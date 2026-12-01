//! Workspace configuration: parsing, validation, and the typed model.
//!
//! Loading resolves `<workspace>/tessik.toml`, rejects unknown fields at every
//! level, and validates every rule before any container runtime is involved.
//! Nothing in this module executes a process.

mod error;
mod load;
mod model;
mod validate;

pub use error::ConfigError;
pub use load::{CONFIG_FILE, load_workspace_config, parse_workspace_config};
pub use model::{
    APP_IMAGE, Health, Readiness, ServiceConfig, ServiceRole, Setup, WORKSPACE_MOUNT,
    WorkspaceConfig,
};
pub use validate::validate_workspace_config;
