//! Black-box helpers for driving the real `tessikd` binary.
//!
//! The only seam is the daemon process itself: each [`TestDaemon`] owns a
//! `TempDir` containing the Unix socket, the data directory, and the captured
//! stderr log. Nothing here mocks the protocol or reaches into daemon internals.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tessik_protocol::Client;
use tokio::process::{Child, Command};
use tokio::time::sleep;

/// Name of the daemon binary this testkit spawns.
const DAEMON_BINARY: &str = "tessikd";
/// How often readiness is probed while waiting for the daemon.
const READY_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long the daemon may take to answer `contract.version`.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the daemon may take to exit after SIGTERM.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Failures a test can hit while building, spawning, or stopping a daemon.
#[derive(Debug, thiserror::Error)]
pub enum TestkitError {
    /// The binary was not built next to the test executable.
    #[error("missing `{name}` binary at `{path}`; run `cargo build --workspace` first")]
    MissingBinary { name: String, path: PathBuf },
    /// The daemon process could not be started.
    #[error("failed to spawn `{name}`: {source}")]
    Spawn {
        name: String,
        #[source]
        source: io::Error,
    },
    /// The daemon exited before it became ready to serve.
    #[error("daemon exited before it became ready ({status}); stderr:\n{stderr}")]
    ExitedEarly { status: String, stderr: String },
    /// The daemon never answered `contract.version` in time.
    #[error(
        "daemon did not become ready within {timeout:?} (last error: {last_error}); stderr:\n{stderr}"
    )]
    ReadyTimeout {
        timeout: Duration,
        last_error: String,
        stderr: String,
    },
    /// The daemon did not stop the way the contract requires.
    #[error("daemon shutdown failed: {message}; stderr:\n{stderr}")]
    Shutdown { message: String, stderr: String },
    /// Local filesystem work failed.
    #[error("testkit I/O failed: {0}")]
    Io(#[from] io::Error),
    /// The typed client reported a protocol error.
    #[error("protocol error: {0}")]
    Protocol(#[from] tessik_protocol::ProtocolError),
}

/// Resolves a compiled binary next to the current test executable.
///
/// Test executables normally live at `target/<profile>/deps/<test>-<hash>`,
/// so sibling binaries live two directories up at `target/<profile>/<name>`.
/// Cargo versions that use a build directory instead nest the test executable
/// under `target/<profile>/build/<pkg>/<hash>/out`, so the search walks up to
/// the profile directory rather than relying on a fixed depth.
pub fn binary(name: &str) -> Result<PathBuf, TestkitError> {
    let current = std::env::current_exe()?;
    let file_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);

    // At most six ancestors covers both `deps/<test>` and
    // `build/<pkg>/<hash>/out/<test>` before reaching `target/<profile>`.
    let mut dir = current.parent();
    for _ in 0..6 {
        let Some(candidate_dir) = dir else { break };
        let candidate = candidate_dir.join(&file_name);
        if candidate.is_file() {
            return Ok(candidate);
        }
        dir = candidate_dir.parent();
    }

    let expected = current
        .parent()
        .and_then(Path::parent)
        .map(|target_dir| target_dir.join(&file_name))
        .unwrap_or_else(|| PathBuf::from(&file_name));
    Err(TestkitError::MissingBinary {
        name: name.to_owned(),
        path: expected,
    })
}

/// A running `tessikd` child together with its private temporary workspace.
#[derive(Debug)]
pub struct TestDaemon {
    child: Child,
    // Owns the socket, data dir, and stderr log; removed when dropped.
    _tempdir: TempDir,
    pid: u32,
    socket: PathBuf,
    data_dir: PathBuf,
    stderr_path: PathBuf,
}

impl TestDaemon {
    /// Spawns `tessikd` in a fresh temp directory and waits until it serves
    /// `contract.version`.
    pub async fn spawn() -> Result<Self, TestkitError> {
        let binary = binary(DAEMON_BINARY)?;

        let tempdir = TempDir::new()?;
        let socket = tempdir.path().join("tessikd.sock");
        let data_dir = tempdir.path().join("data");
        let stderr_path = tempdir.path().join("tessikd.stderr.log");

        let stderr_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&stderr_path)?;

        let mut child = Command::new(&binary)
            .arg("--socket")
            .arg(&socket)
            .arg("--data-dir")
            .arg(&data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| TestkitError::Spawn {
                name: DAEMON_BINARY.to_owned(),
                source,
            })?;

        let pid = child.id().ok_or_else(|| TestkitError::Spawn {
            name: DAEMON_BINARY.to_owned(),
            source: io::Error::other("spawned daemon reported no process id"),
        })?;

        let started = Instant::now();
        loop {
            if let Some(status) = child.try_wait().map_err(|source| TestkitError::Spawn {
                name: DAEMON_BINARY.to_owned(),
                source,
            })? {
                let stderr = read_stderr(&stderr_path).await;
                return Err(TestkitError::ExitedEarly {
                    status: status.to_string(),
                    stderr,
                });
            }

            let remaining = READY_TIMEOUT.saturating_sub(started.elapsed());
            let probe = tokio::time::timeout(remaining, async {
                let mut client = Client::connect(&socket).await?;
                let result = client.contract_version().await;
                let _ = client.close().await;
                result
            })
            .await;

            match probe {
                Ok(Ok(_)) => {
                    return Ok(Self {
                        child,
                        _tempdir: tempdir,
                        pid,
                        socket,
                        data_dir,
                        stderr_path,
                    });
                }
                Ok(Err(error)) => {
                    if started.elapsed() >= READY_TIMEOUT {
                        return Err(
                            fail_not_ready(&mut child, &stderr_path, error.to_string()).await
                        );
                    }
                }
                Err(_) => {
                    let message = format!(
                        "readiness probe did not finish within {remaining:?} of its budget"
                    );
                    return Err(fail_not_ready(&mut child, &stderr_path, message).await);
                }
            }

            sleep(READY_POLL_INTERVAL).await;
        }
    }

    /// Path of the Unix socket the daemon listens on.
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Path of the daemon's data directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Process id of the running daemon.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Opens a fresh typed client connected to the daemon.
    pub async fn connect(&self) -> Result<Client, TestkitError> {
        Ok(Client::connect(&self.socket).await?)
    }

    /// Everything the daemon has written to stderr so far.
    pub async fn stderr(&self) -> String {
        read_stderr(&self.stderr_path).await
    }

    /// Stops the daemon with SIGTERM and verifies a clean exit and socket removal.
    pub async fn shutdown(mut self) -> Result<(), TestkitError> {
        // SAFETY: `pid` belongs to the child this value still owns, so it has
        // not been reaped and the pid cannot have been recycled.
        if unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGTERM) } != 0 {
            let message = format!(
                "failed to send SIGTERM to pid {}: {}",
                self.pid,
                io::Error::last_os_error()
            );
            let stderr = self.stderr().await;
            return Err(TestkitError::Shutdown { message, stderr });
        }

        let waited = tokio::time::timeout(SHUTDOWN_TIMEOUT, self.child.wait()).await;
        let status = match waited {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                let message = format!("failed to wait for daemon exit: {error}");
                let stderr = self.stderr().await;
                return Err(TestkitError::Shutdown { message, stderr });
            }
            Err(_) => {
                let _ = self.child.start_kill();
                let _ = self.child.wait().await;
                let message = format!("daemon did not exit within {SHUTDOWN_TIMEOUT:?} of SIGTERM");
                let stderr = self.stderr().await;
                return Err(TestkitError::Shutdown { message, stderr });
            }
        };

        if !status.success() {
            let message = format!("daemon exited with {status}");
            let stderr = self.stderr().await;
            return Err(TestkitError::Shutdown { message, stderr });
        }

        if self.socket.exists() {
            let message = format!(
                "daemon left its socket at {} after shutdown",
                self.socket.display()
            );
            let stderr = self.stderr().await;
            return Err(TestkitError::Shutdown { message, stderr });
        }

        Ok(())
    }
}

async fn fail_not_ready(child: &mut Child, stderr_path: &Path, last_error: String) -> TestkitError {
    let _ = child.start_kill();
    let _ = child.wait().await;
    let stderr = read_stderr(stderr_path).await;
    TestkitError::ReadyTimeout {
        timeout: READY_TIMEOUT,
        last_error,
        stderr,
    }
}

async fn read_stderr(path: &Path) -> String {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(error) => format!("<failed to read stderr log {}: {error}>", path.display()),
    }
}
