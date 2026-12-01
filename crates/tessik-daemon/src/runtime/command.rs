//! The single process seam for container runtime invocations.
//!
//! Every driver operation builds an argv vector and hands it here. The child
//! is spawned without a shell, with stdin closed, its own inherited
//! environment plus the configured extra pairs, and a deadline. A child that
//! outlives the deadline is killed and reaped before the deadline error is
//! returned, so no runtime process survives a timed-out operation.
//!
//! [`checked`] maps a nonzero exit to [`RuntimeError::Command`]; [`unchecked`]
//! returns the completed invocation, including a nonzero status, for callers
//! such as `exec` where a target's exit code is data rather than a driver
//! failure.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::time::timeout;

use super::error::RuntimeError;

/// Captured output of one completed runtime invocation.
#[derive(Debug)]
pub(crate) struct Output {
    /// Raw stdout bytes.
    pub(crate) stdout: Vec<u8>,
    /// Raw stderr bytes.
    pub(crate) stderr: Vec<u8>,
    /// Exit code, or `None` when the child died on a signal.
    pub(crate) exit_code: Option<i32>,
}

/// Runs one invocation and maps a nonzero exit to a command failure.
pub(crate) async fn checked(
    operation: &str,
    binary: &Path,
    args: &[String],
    env: &[(OsString, OsString)],
    deadline: Duration,
) -> Result<Output, RuntimeError> {
    let output = unchecked(operation, binary, args, env, deadline).await?;
    match output.exit_code {
        Some(0) => Ok(output),
        exit_code => Err(RuntimeError::command(operation, exit_code, &output.stderr)),
    }
}

/// Runs one invocation, returning its output and status whatever the status.
pub(crate) async fn unchecked(
    operation: &str,
    binary: &Path,
    args: &[String],
    env: &[(OsString, OsString)],
    deadline: Duration,
) -> Result<Output, RuntimeError> {
    let mut command = tokio::process::Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in env {
        command.env(key, value);
    }

    let mut child = command
        .spawn()
        .map_err(|source| RuntimeError::io(operation, source))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RuntimeError::invalid_output(operation, "stdout pipe missing"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| RuntimeError::invalid_output(operation, "stderr pipe missing"))?;

    let waited = {
        let collect = async {
            let (stdout, stderr) = tokio::join!(read_pipe(stdout), read_pipe(stderr));
            // Wait concurrently with draining so a chatty child cannot block
            // on a full pipe while the driver waits for its status.
            let status = child.wait().await?;
            let stdout = stdout?;
            let stderr = stderr?;
            Ok::<Output, io::Error>(Output {
                stdout,
                stderr,
                exit_code: status.code(),
            })
        };
        timeout(deadline, collect).await
    };

    match waited {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(source)) => {
            finish(&mut child).await;
            Err(RuntimeError::io(operation, source))
        }
        Err(_) => {
            finish(&mut child).await;
            Err(RuntimeError::deadline(operation, deadline))
        }
    }
}

/// Reads one child pipe to EOF.
async fn read_pipe<R>(mut pipe: R) -> io::Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = Vec::new();
    pipe.read_to_end(&mut buffer).await?;
    Ok(buffer)
}

/// Kills and reaps a child that is no longer being awaited.
async fn finish(child: &mut tokio::process::Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}
