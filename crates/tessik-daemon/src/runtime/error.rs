//! Failures surfaced by the container runtime driver.
//!
//! Every variant names the operation that failed, so a caller can report the
//! failed step without parsing prose. Provisioning (ADE-19) is the layer that
//! maps these driver failures onto domain error codes; the driver itself only
//! classifies what went wrong.

use std::io;
use std::time::Duration;

/// Most stderr bytes retained from a failed runtime command.
///
/// Container engines can emit long diagnostics; keeping only the tail bounds
/// the error value while preserving the line that usually names the cause.
pub const STDERR_TAIL_LIMIT: usize = 2048;

/// A container runtime failure.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// No usable container runtime was found.
    #[error("runtime detection failed: no usable runtime among {candidates:?}; {remedy}")]
    Unavailable {
        /// Candidates that were probed, in detection order.
        candidates: Vec<String>,
        /// Operator-facing action that would make a runtime available.
        remedy: String,
    },
    /// A runtime invocation exited with a nonzero status.
    #[error("`{operation}` exited with {exit_code:?}: {stderr_tail}")]
    Command {
        /// Operation that failed, for example `pull`.
        operation: String,
        /// Process exit code, or `None` when the child died on a signal.
        exit_code: Option<i32>,
        /// Tail of the child's stderr.
        stderr_tail: String,
    },
    /// A runtime invocation exceeded its deadline and was killed.
    #[error("`{operation}` exceeded its {timeout:?} deadline")]
    Deadline {
        /// Operation that timed out, for example `exec`.
        operation: String,
        /// Deadline the operation was given.
        timeout: Duration,
    },
    /// The runtime binary could not be spawned or its pipes could not be read.
    #[error("`{operation}` could not run: {source}")]
    Io {
        /// Operation that failed to start or communicate.
        operation: String,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The runtime succeeded but printed output the driver cannot interpret.
    #[error("`{operation}` returned invalid output: {detail}")]
    InvalidOutput {
        /// Operation whose output was invalid.
        operation: String,
        /// What was wrong with the output.
        detail: String,
    },
}

impl RuntimeError {
    /// Builds an unavailable-runtime failure.
    pub(crate) fn unavailable(
        candidates: impl IntoIterator<Item = String>,
        remedy: impl Into<String>,
    ) -> Self {
        Self::Unavailable {
            candidates: candidates.into_iter().collect(),
            remedy: remedy.into(),
        }
    }

    /// Builds a nonzero-exit failure, keeping the stderr tail and exit code.
    pub(crate) fn command(
        operation: impl Into<String>,
        exit_code: Option<i32>,
        stderr: &[u8],
    ) -> Self {
        Self::Command {
            operation: operation.into(),
            exit_code,
            stderr_tail: stderr_tail(stderr),
        }
    }

    /// Builds a deadline failure.
    pub(crate) fn deadline(operation: impl Into<String>, timeout: Duration) -> Self {
        Self::Deadline {
            operation: operation.into(),
            timeout,
        }
    }

    /// Builds an I/O failure.
    pub(crate) fn io(operation: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            operation: operation.into(),
            source,
        }
    }

    /// Builds an invalid-output failure.
    pub(crate) fn invalid_output(operation: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::InvalidOutput {
            operation: operation.into(),
            detail: detail.into(),
        }
    }

    /// Returns the probed candidates for an unavailable runtime.
    pub fn candidates(&self) -> Option<&[String]> {
        match self {
            Self::Unavailable { candidates, .. } => Some(candidates),
            _ => None,
        }
    }

    /// Returns the operation that failed; detection reports `detect`.
    pub fn operation(&self) -> &str {
        match self {
            Self::Unavailable { .. } => "detect",
            Self::Command { operation, .. }
            | Self::Deadline { operation, .. }
            | Self::Io { operation, .. }
            | Self::InvalidOutput { operation, .. } => operation,
        }
    }

    /// Returns the retained stderr tail for a nonzero-exit failure.
    pub fn stderr_tail(&self) -> Option<&str> {
        match self {
            Self::Command { stderr_tail, .. } => Some(stderr_tail),
            _ => None,
        }
    }
}

/// Keeps the last [`STDERR_TAIL_LIMIT`] bytes of `stderr`, decoded lossily.
fn stderr_tail(stderr: &[u8]) -> String {
    let start = stderr.len().saturating_sub(STDERR_TAIL_LIMIT);
    String::from_utf8_lossy(&stderr[start..]).into_owned()
}
