//! Container runtime driver.
//!
//! This module is the only place in the daemon that executes a container
//! engine. Everything above it works with workspace configuration, domain
//! errors, and the protocol; nothing above it builds a runtime argv vector.
//!
//! Boundaries and invariants:
//!
//! - **No shell.** Every invocation is an argv vector handed to the runtime
//!   binary directly, so a service image, label, or command argument that
//!   contains spaces, quotes, or `;` stays one argument.
//! - **Every invocation has a deadline.** Runtime commands use the default
//!   command deadline (30 seconds); `exec` uses the caller's timeout and
//!   `stop` is given its shutdown timeout plus a five-second grace. A child
//!   that outlives its deadline is killed and reaped, never left running.
//! - **Detection order.** `TESSIK_RUNTIME`, when set and non-empty, names the
//!   binary and is probed alone. Otherwise rootless Podman is tried first and
//!   Docker second; a rootful or broken Podman falls through to Docker.
//!   `DetectionConfig::search_path` restricts resolution to one directory
//!   instead of scanning `PATH`.
//! - **Mounts use `-v`.** A bind or volume mount renders as one
//!   `-v <source>:<target>` argument. `--mount` parses its value as CSV, so a
//!   workspace path containing a comma would corrupt the spec or inject a
//!   flag; `-v` keeps commas and spaces intact. Residual limitation: a bind
//!   source containing `:` cannot be represented by `-v`; real engines reject
//!   it loudly rather than mis-mounting, and Provisioning (ADE-19) owns
//!   workspace-path validation.
//! - **Errors are classified, not translated.** [`RuntimeError`] names the
//!   failed operation and keeps the stderr tail. A nonzero runtime exit is a
//!   driver failure for every operation except `exec`, where the target's
//!   exit code, stdout, and stderr are data. Provisioning (ADE-19) is the
//!   layer that maps these driver failures onto domain error codes.

mod command;
mod detect;
mod driver;
mod error;
mod labels;

pub use detect::{DetectionConfig, RuntimeHandle, detect};
pub use driver::{
    ContainerSpec, ContainerState, ContainerStatus, DEFAULT_COMMAND_DEADLINE, ExecOutput, Mount,
    Runtime, RuntimeKind,
};
pub use error::{RuntimeError, STDERR_TAIL_LIMIT};
pub use labels::{
    Labels, MANAGED_LABEL, MANAGED_VALUE, ROLE_LABEL, SERVICE_LABEL, SESSION_LABEL, WORKSPACE_LABEL,
};
