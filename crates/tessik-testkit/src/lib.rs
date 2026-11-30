//! Black-box helpers for driving the real `tessikd` binary.
//!
//! The seams are the real processes and two test doubles: the `tessikd`
//! daemon ([`TestDaemon`]), the `tessik` CLI ([`TestCommand`]), a temporary
//! [`Workspace`] tree, and a [`FixedClock`] for time. Each [`TestDaemon`] owns
//! a `TempDir` containing the Unix socket, the data directory, and the captured
//! stdout and stderr logs. Nothing here mocks the protocol or reaches into
//! daemon internals.

pub mod clock;
pub mod workspace;

pub use clock::FixedClock;
pub use workspace::Workspace;

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tessik_protocol::Client;
use tokio::time::sleep;

/// Name of the daemon binary this testkit spawns.
const DAEMON_BINARY: &str = "tessikd";
/// Name of the CLI binary this testkit drives.
const CLI_BINARY: &str = "tessik";
/// How often readiness is probed while waiting for the daemon.
const READY_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long the daemon may take to answer `contract.version`.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the daemon may take to exit after SIGTERM.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the stopped daemon is checked for exit.
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(10);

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
pub fn binary(name: &str) -> Result<PathBuf, TestkitError> {
    binary_or_override(name, None)
}

/// Resolves a compiled binary, preferring an explicit override path.
///
/// An override that names an existing file wins over the search next to the
/// test executable; an override that does not exist is reported as
/// [`TestkitError::MissingBinary`] rather than silently falling back to the
/// search, so a mistyped path never masks itself behind a stale build.
pub fn binary_or_override(
    name: &str,
    override_path: Option<&Path>,
) -> Result<PathBuf, TestkitError> {
    if let Some(path) = override_path {
        return if path.is_file() {
            Ok(path.to_path_buf())
        } else {
            Err(TestkitError::MissingBinary {
                name: name.to_owned(),
                path: path.to_path_buf(),
            })
        };
    }
    search_for_binary(name)
}

/// Walks up from the test executable looking for a sibling binary.
///
/// Test executables normally live at `target/<profile>/deps/<test>-<hash>`,
/// so sibling binaries live two directories up at `target/<profile>/<name>`.
/// Cargo versions that use a build directory instead nest the test executable
/// under `target/<profile>/build/<pkg>/<hash>/out`, so the search walks up to
/// the profile directory rather than relying on a fixed depth.
fn search_for_binary(name: &str) -> Result<PathBuf, TestkitError> {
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

/// A synchronous child process invocation with a cleared environment.
///
/// Arguments, environment variables, and the program are accumulated on the
/// builder; [`TestCommand::output`] runs the process with stdin closed and
/// both output streams captured.
#[derive(Debug)]
pub struct TestCommand {
    program: PathBuf,
    args: Vec<OsString>,
    envs: Vec<(OsString, OsString)>,
}

impl TestCommand {
    /// Builds a command for an explicit program path.
    pub fn from_path(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            envs: Vec::new(),
        }
    }

    /// Builds a command for a compiled binary resolved next to the test.
    pub fn binary(name: &str) -> Result<Self, TestkitError> {
        Ok(Self::from_path(binary(name)?))
    }

    /// Appends one argument.
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    /// Appends several arguments in order.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        self
    }

    /// Adds an environment variable for the child.
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.envs
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// Runs the process and collects its exit status and captured output.
    ///
    /// The environment is always cleared, so only variables added with
    /// [`TestCommand::env`] reach the child.
    pub fn output(self) -> Result<std::process::Output, TestkitError> {
        let name = self.program.display().to_string();
        let mut command = std::process::Command::new(&self.program);
        command
            .args(&self.args)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in &self.envs {
            command.env(key, value);
        }
        command
            .output()
            .map_err(|source| TestkitError::Spawn { name, source })
    }
}

/// Binary overrides for the processes the testkit drives.
///
/// Both fields default to `None`, which resolves each binary by searching next
/// to the test executable as [`binary`] does.
#[derive(Debug, Default, Clone)]
pub struct TestDaemonConfig {
    /// Explicit `tessikd` binary to spawn.
    pub daemon_binary: Option<PathBuf>,
    /// Explicit `tessik` binary to drive through [`TestDaemon::cli`].
    pub cli_binary: Option<PathBuf>,
}

/// A running `tessikd` child together with its private temporary directory.
#[derive(Debug)]
pub struct TestDaemon {
    child: std::process::Child,
    // Temporary directory owning the socket, data dir, and both captured logs;
    // removed when dropped.
    _tempdir: TempDir,
    pid: u32,
    socket: PathBuf,
    data_dir: PathBuf,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    cli_binary: Option<PathBuf>,
    // Set once the child has been reaped, so Drop never signals a stale pid.
    finished: bool,
}

impl TestDaemon {
    /// Spawns `tessikd` in a fresh temp directory and waits until it serves
    /// `contract.version`.
    pub async fn spawn() -> Result<Self, TestkitError> {
        Self::spawn_with(TestDaemonConfig::default()).await
    }

    /// Spawns `tessikd` with explicit binary overrides.
    ///
    /// The daemon runs in a fresh temp directory with its socket at
    /// `<tmp>/tessikd.sock` and its data at `<tmp>/data`; stdout and stderr are
    /// captured to separate log files in that directory.
    pub async fn spawn_with(config: TestDaemonConfig) -> Result<Self, TestkitError> {
        let binary = binary_or_override(DAEMON_BINARY, config.daemon_binary.as_deref())?;

        let tempdir = TempDir::new()?;
        let socket = tempdir.path().join("tessikd.sock");
        let data_dir = tempdir.path().join("data");
        let stdout_path = tempdir.path().join("tessikd.stdout.log");
        let stderr_path = tempdir.path().join("tessikd.stderr.log");

        let stdout_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&stdout_path)?;
        let stderr_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&stderr_path)?;

        let mut child = std::process::Command::new(&binary)
            .arg("--socket")
            .arg(&socket)
            .arg("--data-dir")
            .arg(&data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .map_err(|source| TestkitError::Spawn {
                name: DAEMON_BINARY.to_owned(),
                source,
            })?;

        let pid = child.id();
        let started = Instant::now();
        let mut last_error = String::from("daemon has not answered contract.version yet");

        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let stderr = read_log(&stderr_path).await;
                    return Err(TestkitError::ExitedEarly {
                        status: status.to_string(),
                        stderr,
                    });
                }
                Ok(None) => {}
                Err(source) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(TestkitError::Spawn {
                        name: DAEMON_BINARY.to_owned(),
                        source,
                    });
                }
            }

            let remaining = READY_TIMEOUT.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(fail_not_ready(&mut child, &stderr_path, last_error).await);
            }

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
                        stdout_path,
                        stderr_path,
                        cli_binary: config.cli_binary,
                        finished: false,
                    });
                }
                Ok(Err(error)) => last_error = error.to_string(),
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
        read_log(&self.stderr_path).await
    }

    /// Everything the daemon has written to stdout so far.
    pub async fn stdout(&self) -> String {
        read_log(&self.stdout_path).await
    }

    /// Builds the `tessik` CLI command pointed at this daemon's socket.
    ///
    /// The global `--socket <path>` pair is already present, so callers append
    /// only the subcommand, for example `.arg("version")`.
    pub fn cli(&self) -> Result<TestCommand, TestkitError> {
        let binary = binary_or_override(CLI_BINARY, self.cli_binary.as_deref())?;
        Ok(TestCommand::from_path(binary)
            .arg("--socket")
            .arg(&self.socket))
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

        let started = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    // Reaped: Drop must not signal this pid again.
                    self.finished = true;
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
                    return Ok(());
                }
                Ok(None) => {
                    if started.elapsed() >= SHUTDOWN_TIMEOUT {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        self.finished = true;
                        let message =
                            format!("daemon did not exit within {SHUTDOWN_TIMEOUT:?} of SIGTERM");
                        let stderr = self.stderr().await;
                        return Err(TestkitError::Shutdown { message, stderr });
                    }
                    sleep(SHUTDOWN_POLL_INTERVAL).await;
                }
                Err(error) => {
                    let message = format!("failed to wait for daemon exit: {error}");
                    let stderr = self.stderr().await;
                    return Err(TestkitError::Shutdown { message, stderr });
                }
            }
        }
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // Reap synchronously so a panicking test leaves no child process
        // behind. Never panic here, even if the child is already gone.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn fail_not_ready(
    child: &mut std::process::Child,
    stderr_path: &Path,
    last_error: String,
) -> TestkitError {
    let _ = child.kill();
    let _ = child.wait();
    let stderr = read_log(stderr_path).await;
    TestkitError::ReadyTimeout {
        timeout: READY_TIMEOUT,
        last_error,
        stderr,
    }
}

async fn read_log(path: &Path) -> String {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(error) => format!("<failed to read log {}: {error}>", path.display()),
    }
}
