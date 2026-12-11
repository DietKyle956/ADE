//! Black-box helpers for driving the real `tessikd` binary.
//!
//! The seams are the real processes and two test doubles: the `tessikd`
//! daemon ([`TestDaemon`]), the `tessik` CLI ([`TestCommand`]), a temporary
//! [`Workspace`] tree, and a [`FixedClock`] for time. A [`TestDaemon`] spawned
//! through the default modes owns a `TempDir` containing the Unix socket, the
//! data directory, and the captured stdout and stderr logs. A daemon spawned
//! with [`TestDaemon::spawn_at`] instead lives in the caller's
//! [`DaemonLayout`]: only the private log directory is owned by the testkit.
//! Nothing here mocks the protocol or reaches into daemon internals.

pub mod clock;
pub mod detached;
pub mod fake_runtime;
pub mod layout;
pub mod workspace;

pub use clock::FixedClock;
pub use detached::AutoDaemon;
pub use fake_runtime::{FAKE_RUNTIME_BINARY, FakeRuntime, Invocation};
pub use layout::DaemonLayout;
pub use workspace::Workspace;

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tessik_protocol::paths::{
    APP_DIR, DATA_DIR_ENV, INSTANCE_LOCK_FILE, PID_FILE, SOCKET_ENV, SOCKET_FILE, SPAWN_LOCK_FILE,
};
use tessik_protocol::{Client, ProtocolError};
use tokio::time::sleep;

/// Name of the daemon binary this testkit spawns.
pub(crate) const DAEMON_BINARY: &str = "tessikd";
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
    /// The fake runtime wrote JSON the helper could not decode.
    #[error("fake runtime JSON failed: {0}")]
    Json(#[from] serde_json::Error),
    /// The fake runtime wrote state the helper could not interpret.
    #[error("fake runtime state error: {0}")]
    State(String),
    /// A child process outlived its output budget.
    #[error("`{program}` did not exit within {timeout:?}")]
    CommandTimeout { program: String, timeout: Duration },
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

/// Runs a process, retrying briefly while its executable is still being
/// written.
///
/// Linux reports `ETXTBSY` (`ErrorKind::ExecutableFileBusy`) when one test
/// spawns while a test that forked concurrently still holds the write
/// descriptor for a freshly copied executable. That descriptor closes when the
/// other child execs, so a short bounded retry keeps parallel test binaries
/// from turning the race into a failure.
fn retry_while_executable_busy<T>(run: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_while_executable_busy_with(run, MAX_RETRIES, RETRY_DELAY)
}

/// Retries allowed after the first attempt; the final attempt's error is
/// returned.
const MAX_RETRIES: u32 = 100;
/// Delay between attempts while the executable is busy.
const RETRY_DELAY: Duration = Duration::from_millis(10);

/// Retries a busy executable with an explicit policy, so tests can exercise
/// retries and exhaustion without waiting.
fn retry_while_executable_busy_with<T>(
    mut run: impl FnMut() -> io::Result<T>,
    max_retries: u32,
    retry_delay: Duration,
) -> io::Result<T> {
    let mut retries = 0;
    loop {
        match run() {
            Err(source)
                if source.kind() == io::ErrorKind::ExecutableFileBusy && retries < max_retries =>
            {
                retries += 1;
                std::thread::sleep(retry_delay);
            }
            result => return result,
        }
    }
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
        retry_while_executable_busy(|| command.output())
            .map_err(|source| TestkitError::Spawn { name, source })
    }

    /// Runs the process, failing with [`TestkitError::CommandTimeout`] if it
    /// has not exited within `timeout`.
    ///
    /// The stdin/stdout/stderr setup and the cleared environment match
    /// [`TestCommand::output`]. On timeout the child is killed and reaped
    /// before the error is returned.
    pub fn output_within(self, timeout: Duration) -> Result<std::process::Output, TestkitError> {
        /// How often the child is polled for exit.
        const POLL_INTERVAL: Duration = Duration::from_millis(10);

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

        let mut child = retry_while_executable_busy(|| command.spawn()).map_err(|source| {
            TestkitError::Spawn {
                name: name.clone(),
                source,
            }
        })?;

        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => {
                    return child
                        .wait_with_output()
                        .map_err(|source| TestkitError::Spawn { name, source });
                }
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(TestkitError::CommandTimeout {
                            program: name,
                            timeout,
                        });
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(source) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(TestkitError::Spawn { name, source });
                }
            }
        }
    }
}

/// How the testkit points a spawned daemon at its socket and data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonPaths {
    /// Explicit `--socket`/`--data-dir` flags into the daemon temp dir (default).
    Flags,
    /// Isolated XDG env only, no path flags.
    Xdg,
    /// `TESSIK_SOCKET`/`TESSIK_DATA_DIR` overrides plus decoy XDG dirs, no path flags.
    EnvOverrides,
    /// Caller-supplied explicit flags, combined with `config.env`.
    Explicit { socket: PathBuf, data_dir: PathBuf },
}

/// Knobs for spawning a daemon: binary overrides, extra child-only environment,
/// and how the socket and data directory are conveyed.
#[derive(Debug, Clone)]
pub struct TestDaemonConfig {
    /// Explicit `tessikd` binary to spawn.
    pub daemon_binary: Option<PathBuf>,
    /// Explicit `tessik` binary to drive through [`TestDaemon::cli`].
    pub cli_binary: Option<PathBuf>,
    /// Extra child-only env vars applied after the mode vars (these win on conflict).
    pub env: Vec<(OsString, OsString)>,
    /// How the socket and data directory are pointed at.
    pub paths: DaemonPaths,
}

impl Default for TestDaemonConfig {
    fn default() -> Self {
        Self {
            daemon_binary: None,
            cli_binary: None,
            env: Vec::new(),
            paths: DaemonPaths::Flags,
        }
    }
}

/// A running `tessikd` child together with the directories it owns.
///
/// Daemons spawned with [`TestDaemon::spawn`] or
/// [`TestDaemon::spawn_with`] own a private `TempDir` that holds the socket,
/// the data directory, and the captured logs. Daemons spawned with
/// [`TestDaemon::spawn_at`] instead live at the caller's [`DaemonLayout`];
/// only the private directory holding the captured logs belongs to the
/// testkit, and the caller's paths are never removed.
#[derive(Debug)]
pub struct TestDaemon {
    child: std::process::Child,
    // Private temporary directory. For the default modes it owns the socket,
    // data dir, and both captured logs; for `spawn_at` it holds only the
    // captured logs. Removed when dropped.
    _tempdir: Option<TempDir>,
    pid: u32,
    socket: PathBuf,
    data_dir: PathBuf,
    runtime_dir: PathBuf,
    xdg_runtime_dir: Option<PathBuf>,
    xdg_data_home: Option<PathBuf>,
    env: Vec<(OsString, OsString)>,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    cli_binary: Option<PathBuf>,
    // Set once the child has been reaped, so Drop never signals a stale pid.
    finished: bool,
}

/// The paths and child environment a spawn mode implies.
struct SpawnLayout {
    socket: PathBuf,
    data_dir: PathBuf,
    runtime_dir: PathBuf,
    xdg_runtime_dir: Option<PathBuf>,
    xdg_data_home: Option<PathBuf>,
    env: Vec<(OsString, OsString)>,
    args: Vec<OsString>,
}

/// Computes the socket, data dir, runtime dir, child env, and CLI args for a
/// spawn mode inside `tmp`.
///
/// `extra_env` is applied after the mode's own variables and wins on conflict,
/// matching how later [`std::process::Command::env`] calls override earlier
/// ones.
fn resolve_layout(
    paths: DaemonPaths,
    tmp: &Path,
    extra_env: &[(OsString, OsString)],
) -> SpawnLayout {
    let mut env: Vec<(OsString, OsString)> = Vec::new();
    let mut args: Vec<OsString> = Vec::new();

    let (socket, data_dir, runtime_dir, xdg_runtime_dir, xdg_data_home) = match paths {
        DaemonPaths::Flags => {
            let socket = tmp.join(SOCKET_FILE);
            let data_dir = tmp.join("data");
            args.push("--socket".into());
            args.push(socket.clone().into_os_string());
            args.push("--data-dir".into());
            args.push(data_dir.clone().into_os_string());
            (socket, data_dir, tmp.to_path_buf(), None, None)
        }
        DaemonPaths::Xdg => {
            let xdg_runtime_dir = tmp.join("xdg").join("runtime");
            let xdg_data_home = tmp.join("xdg").join("data");
            env.push((
                OsString::from("XDG_RUNTIME_DIR"),
                xdg_runtime_dir.clone().into_os_string(),
            ));
            env.push((
                OsString::from("XDG_DATA_HOME"),
                xdg_data_home.clone().into_os_string(),
            ));
            let runtime_dir = xdg_runtime_dir.join(APP_DIR);
            (
                runtime_dir.join(SOCKET_FILE),
                xdg_data_home.join(APP_DIR),
                runtime_dir,
                Some(xdg_runtime_dir),
                Some(xdg_data_home),
            )
        }
        DaemonPaths::EnvOverrides => {
            let socket = tmp.join(SOCKET_FILE);
            let data_dir = tmp.join("data");
            let xdg_runtime_dir = tmp.join("xdg").join("runtime");
            let xdg_data_home = tmp.join("xdg").join("data");
            env.push((OsString::from(SOCKET_ENV), socket.clone().into_os_string()));
            env.push((
                OsString::from(DATA_DIR_ENV),
                data_dir.clone().into_os_string(),
            ));
            env.push((
                OsString::from("XDG_RUNTIME_DIR"),
                xdg_runtime_dir.clone().into_os_string(),
            ));
            env.push((
                OsString::from("XDG_DATA_HOME"),
                xdg_data_home.clone().into_os_string(),
            ));
            let runtime_dir = socket
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| tmp.to_path_buf());
            (
                socket,
                data_dir,
                runtime_dir,
                Some(xdg_runtime_dir),
                Some(xdg_data_home),
            )
        }
        DaemonPaths::Explicit { socket, data_dir } => {
            args.push("--socket".into());
            args.push(socket.clone().into_os_string());
            args.push("--data-dir".into());
            args.push(data_dir.clone().into_os_string());
            let runtime_dir = socket
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| tmp.to_path_buf());
            (socket, data_dir, runtime_dir, None, None)
        }
    };

    for (key, value) in extra_env {
        if let Some(slot) = env
            .iter_mut()
            .find(|(existing, _)| existing.as_os_str() == key.as_os_str())
        {
            slot.1 = value.clone();
        } else {
            env.push((key.clone(), value.clone()));
        }
    }

    SpawnLayout {
        socket,
        data_dir,
        runtime_dir,
        xdg_runtime_dir,
        xdg_data_home,
        env,
        args,
    }
}

impl TestDaemon {
    /// Spawns `tessikd` in a fresh temp directory and waits until a client
    /// completes the contract handshake against it.
    pub async fn spawn() -> Result<Self, TestkitError> {
        Self::spawn_with(TestDaemonConfig::default()).await
    }

    /// Spawns `tessikd` with the given configuration and waits until a client
    /// completes the contract handshake against it.
    ///
    /// Readiness is [`Client::connect`] succeeding: the typed client negotiates
    /// `contract.version` before it hands back a connection, so a ready daemon
    /// has accepted this client's protocol major.
    ///
    /// The daemon always runs in a fresh temp directory, and its environment is
    /// cleared so only the variables implied by [`TestDaemonConfig::paths`] plus
    /// [`TestDaemonConfig::env`] reach it. Where the socket and data directory
    /// land depends on the path mode; stdout and stderr are captured to separate
    /// log files in the temp directory.
    pub async fn spawn_with(config: TestDaemonConfig) -> Result<Self, TestkitError> {
        let binary = binary_or_override(DAEMON_BINARY, config.daemon_binary.as_deref())?;

        let tempdir = TempDir::new()?;
        let SpawnLayout {
            socket,
            data_dir,
            runtime_dir,
            xdg_runtime_dir,
            xdg_data_home,
            env,
            args,
        } = resolve_layout(config.paths, tempdir.path(), &config.env);
        let stdout_path = tempdir.path().join("tessikd.stdout.log");
        let stderr_path = tempdir.path().join("tessikd.stderr.log");

        let mut child = spawn_child(&binary, &args, &env, &stdout_path, &stderr_path)?;
        let pid = child.id();
        wait_until_ready(&mut child, &socket, &stderr_path).await?;

        Ok(Self {
            child,
            _tempdir: Some(tempdir),
            pid,
            socket,
            data_dir,
            runtime_dir,
            xdg_runtime_dir,
            xdg_data_home,
            env,
            stdout_path,
            stderr_path,
            cli_binary: config.cli_binary,
            finished: false,
        })
    }

    /// Spawns `tessikd` at a caller-chosen [`DaemonLayout`] and waits until a
    /// client completes the contract handshake against it.
    ///
    /// The daemon is pointed at `layout` with explicit `--socket` and
    /// `--data-dir` flags and a cleared environment. Readiness and failure
    /// reporting match [`TestDaemon::spawn_with`]. The testkit does not create
    /// the caller's directories: the daemon creates missing runtime and data
    /// directories itself when it starts.
    ///
    /// The returned daemon owns only a private temporary directory holding the
    /// captured stdout and stderr logs. The caller's socket, runtime, and data
    /// paths are never created, replaced, or removed by the testkit, so they
    /// survive [`TestDaemon::shutdown`] and `Drop`; a clean shutdown still
    /// lets the daemon remove its own socket.
    pub async fn spawn_at(layout: DaemonLayout) -> Result<Self, TestkitError> {
        let binary = binary_or_override(DAEMON_BINARY, None)?;

        let log_dir = TempDir::new()?;
        let stdout_path = log_dir.path().join("tessikd.stdout.log");
        let stderr_path = log_dir.path().join("tessikd.stderr.log");

        let args = vec![
            OsString::from("--socket"),
            layout.socket_path().as_os_str().to_owned(),
            OsString::from("--data-dir"),
            layout.data_dir().as_os_str().to_owned(),
        ];

        let mut child = spawn_child(&binary, &args, &[], &stdout_path, &stderr_path)?;
        let pid = child.id();
        wait_until_ready(&mut child, layout.socket_path(), &stderr_path).await?;

        Ok(Self {
            child,
            _tempdir: Some(log_dir),
            pid,
            socket: layout.socket_path().to_path_buf(),
            data_dir: layout.data_dir().to_path_buf(),
            runtime_dir: layout.runtime_dir().to_path_buf(),
            xdg_runtime_dir: None,
            xdg_data_home: None,
            env: Vec::new(),
            stdout_path,
            stderr_path,
            cli_binary: None,
            finished: false,
        })
    }

    /// Path of the Unix socket the daemon listens on.
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Path of the daemon's data directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Directory the socket lives in and that the daemon owns at runtime.
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    /// The instance lock file guarding a single daemon per runtime directory.
    pub fn instance_lock_path(&self) -> PathBuf {
        self.runtime_dir.join(INSTANCE_LOCK_FILE)
    }

    /// The file in which the daemon publishes the pid of its process.
    pub fn pid_file_path(&self) -> PathBuf {
        self.runtime_dir.join(PID_FILE)
    }

    /// The lock file serialising concurrent daemon spawns.
    pub fn spawn_lock_path(&self) -> PathBuf {
        self.runtime_dir.join(SPAWN_LOCK_FILE)
    }

    /// The `XDG_RUNTIME_DIR` the daemon was given, when the mode sets one.
    pub fn xdg_runtime_dir(&self) -> Option<&Path> {
        self.xdg_runtime_dir.as_deref()
    }

    /// The `XDG_DATA_HOME` the daemon was given, when the mode sets one.
    pub fn xdg_data_home(&self) -> Option<&Path> {
        self.xdg_data_home.as_deref()
    }

    /// Process id of the running daemon.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Opens a fresh typed client connected to the daemon.
    ///
    /// The client completes the contract handshake, so the returned connection
    /// is already negotiated and [`Client::version`] reports the daemon's
    /// version.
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

    /// Builds the `tessik` CLI command with the daemon's child-only environment
    /// and NO socket argument.
    ///
    /// [`TestCommand::output`] clears the environment, so every stored pair is
    /// re-applied here. Callers append the subcommand, for example
    /// `.arg("version")`.
    pub fn cli_with_env(&self) -> Result<TestCommand, TestkitError> {
        let binary = binary_or_override(CLI_BINARY, self.cli_binary.as_deref())?;
        let mut command = TestCommand::from_path(binary);
        for (key, value) in &self.env {
            command = command.env(key, value);
        }
        Ok(command)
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

    /// Kills the daemon with SIGKILL, reaps it, and returns its exit status.
    ///
    /// The socket file itself is not removed, so stale-socket tests can
    /// exercise recovery. With a caller-owned layout ([`TestDaemon::spawn_at`])
    /// every path survives; with the testkit's own `TempDir`
    /// ([`TestDaemon::spawn`] or [`TestDaemon::spawn_with`]) that directory,
    /// socket included, is removed when `self` drops. The child is marked
    /// finished before the reap, so `Drop` never signals the pid again even if
    /// waiting fails.
    pub async fn hard_kill(mut self) -> Result<ExitStatus, TestkitError> {
        let kill_error = self.child.kill();
        // Reaped (or about to be), so Drop must not signal this pid again.
        self.finished = true;

        if let Err(error) = kill_error {
            let message = format!("failed to send SIGKILL to pid {}: {error}", self.pid);
            let stderr = self.stderr().await;
            return Err(TestkitError::Shutdown { message, stderr });
        }

        match self.child.wait() {
            Ok(status) => Ok(status),
            Err(error) => {
                let message = format!("failed to reap daemon pid {}: {error}", self.pid);
                let stderr = self.stderr().await;
                Err(TestkitError::Shutdown { message, stderr })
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

/// Launches `binary` with captured stdout/stderr logs and a cleared
/// environment, then applies `env` on top.
fn spawn_child(
    binary: &Path,
    args: &[OsString],
    env: &[(OsString, OsString)],
    stdout_path: &Path,
    stderr_path: &Path,
) -> Result<Child, TestkitError> {
    let stdout_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(stdout_path)?;
    let stderr_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(stderr_path)?;

    let mut command = std::process::Command::new(binary);
    command
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    for (key, value) in env {
        command.env(key, value);
    }

    retry_while_executable_busy(|| command.spawn()).map_err(|source| TestkitError::Spawn {
        name: DAEMON_BINARY.to_owned(),
        source,
    })
}

/// Polls `Client::connect` against `socket` until the handshake succeeds or
/// the readiness deadline expires.
///
/// The connect call completes the contract handshake, so a returned client has
/// already been accepted by the daemon. On early exit or deadline the child is
/// killed and reaped, and the captured stderr is reported with the error.
async fn wait_until_ready(
    child: &mut Child,
    socket: &Path,
    stderr_path: &Path,
) -> Result<(), TestkitError> {
    let started = Instant::now();
    let mut last_error = String::from("daemon has not answered contract.version yet");

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stderr = read_log(stderr_path).await;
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
            return Err(fail_not_ready(child, stderr_path, last_error).await);
        }

        let probe = tokio::time::timeout(remaining, async {
            // `connect` completes the contract handshake, so a returned
            // client has already been accepted by the daemon.
            let client = Client::connect(socket).await?;
            let version = client.version().clone();
            client.close().await;
            Ok::<_, ProtocolError>(version)
        })
        .await;

        match probe {
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(error)) => last_error = error.to_string(),
            Err(_) => {
                let message =
                    format!("readiness probe did not finish within {remaining:?} of its budget");
                return Err(fail_not_ready(child, stderr_path, message).await);
            }
        }

        sleep(READY_POLL_INTERVAL).await;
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

pub(crate) async fn read_log(path: &Path) -> String {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(error) => format!("<failed to read log {}: {error}>", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use super::retry_while_executable_busy_with;

    #[test]
    fn a_busy_executable_is_retried_until_it_succeeds() {
        let mut calls = 0;
        let result = retry_while_executable_busy_with(
            || {
                calls += 1;
                if calls < 3 {
                    Err(io::Error::from(io::ErrorKind::ExecutableFileBusy))
                } else {
                    Ok(calls)
                }
            },
            10,
            Duration::ZERO,
        );

        assert_eq!(result.expect("third attempt succeeds"), 3);
        assert_eq!(calls, 3);
    }

    #[test]
    fn other_errors_are_returned_without_retrying() {
        let mut calls = 0;
        let result = retry_while_executable_busy_with::<()>(
            || {
                calls += 1;
                Err(io::Error::from(io::ErrorKind::NotFound))
            },
            10,
            Duration::ZERO,
        );

        assert_eq!(
            result.expect_err("not found propagates").kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_persistently_busy_executable_exhausts_the_retries() {
        let mut calls = 0;
        let result = retry_while_executable_busy_with::<()>(
            || {
                calls += 1;
                Err(io::Error::from(io::ErrorKind::ExecutableFileBusy))
            },
            2,
            Duration::ZERO,
        );

        assert_eq!(
            result.expect_err("last busy error is returned").kind(),
            io::ErrorKind::ExecutableFileBusy
        );
        assert_eq!(calls, 3);
    }
}
