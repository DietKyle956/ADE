//! Connect to a running daemon or start one.
//!
//! [`connect_or_spawn`] first tries a plain [`Client::connect`] against the
//! resolved socket. Only when that fails with [`ErrorCode::DaemonUnavailable`]
//! does it fall back to auto-spawn; any other failure (a version mismatch in
//! particular) is returned as-is so an incompatible daemon is never replaced
//! by a second process.
//!
//! Auto-spawn is coordinated across processes with a non-blocking advisory
//! lock on `runtime_dir/tessikd.spawn.lock`. Exactly one client wins the lock
//! and owns the whole spawn-and-ready wait, releasing it only after the daemon
//! accepts connections. A client that loses the lock never spawns; it polls
//! the socket until the same deadline. This is what keeps a burst of clients
//! from starting a daemon each: every loser is a waiter, not a spawner, and
//! the winners' extra children would otherwise race for the daemon's own
//! instance lock.
//!
//! A spawned daemon must outlive this process: it gets a null stdin, its own
//! process group, stdout and stderr redirected to an owner-only log in the
//! data directory, and is never killed here, on success or on deadline. The
//! child is owned by a guard for the whole wait; dropping it hands a
//! still-running daemon to a reaping thread and forgets one already reaped, so
//! no early return leaves a zombie or reaps the same child twice.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use tracing::trace;

use crate::client::Client;
use crate::error::{ErrorCode, ProtocolError};
use crate::paths::{DAEMON_LOG_FILE, ResolvedPaths, SPAWN_LOCK_FILE};

/// Environment variable naming an explicit daemon binary.
///
/// An explicit value is authoritative: if it is missing or not executable the
/// spawn fails instead of falling back to another candidate.
pub const DAEMON_BIN_ENV: &str = "TESSIKD_BIN";

/// Total budget for spawning a daemon and waiting for it to accept clients.
pub const DEFAULT_SPAWN_DEADLINE: Duration = Duration::from_secs(10);

/// File name of the daemon binary, used for the sibling and `PATH` candidates.
const DAEMON_BIN_NAME: &str = "tessikd";

/// How long one readiness probe may take before it is abandoned.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Delay between readiness probes while waiting for a daemon.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// How to find and start a daemon when none is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnOptions {
    /// Explicit daemon binary, from `--daemon-bin`. Overrides the environment.
    pub daemon_bin: Option<PathBuf>,
    /// Total budget for the spawn plus the readiness wait.
    pub deadline: Duration,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            daemon_bin: None,
            deadline: DEFAULT_SPAWN_DEADLINE,
        }
    }
}

/// Owns the daemon this client spawned.
///
/// The child must outlive the client, so dropping the guard never kills it: a
/// still-running child is handed to a reaping thread, while one already reaped
/// by [`SpawnedChild::try_wait`] is simply forgotten. That makes every early
/// return leave exactly one owner of the child and never reaps it twice.
struct SpawnedChild {
    child: Option<Child>,
}

impl SpawnedChild {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    /// Returns the exit status once; a reaped child is forgotten.
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        let status = child.try_wait()?;
        if status.is_some() {
            self.child = None;
        }
        Ok(status)
    }
}

impl Drop for SpawnedChild {
    /// Detaches a still-running child to a reaping thread.
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

/// Returns a connected, handshake-negotiated client, starting a daemon if
/// none is listening on `paths.socket`.
///
/// A running daemon is used immediately and no directory is created and no
/// binary is resolved. Otherwise exactly one racing client spawns, and every
/// client returns either a connected [`Client`] or a protocol error: a
/// [`ErrorCode::DaemonUnavailable`] when no usable daemon appeared within the
/// deadline, or whatever a readiness probe rejected the daemon with (a
/// [`ErrorCode::VersionMismatch`] in particular). The deadline is one budget
/// covering the whole wait.
pub async fn connect_or_spawn(
    paths: &ResolvedPaths,
    options: &SpawnOptions,
) -> Result<Client, ProtocolError> {
    match Client::connect(&paths.socket).await {
        Ok(client) => return Ok(client),
        // Anything else, a version mismatch above all, must not spawn.
        Err(error) if error.code != ErrorCode::DaemonUnavailable => return Err(error),
        Err(error) => trace!(%error, "no daemon answered; falling back to auto-spawn"),
    }

    let deadline = Instant::now() + options.deadline;
    let lock_path = paths.runtime_dir.join(SPAWN_LOCK_FILE);

    ensure_directory(&paths.runtime_dir, paths.owns_runtime_dir)?;
    ensure_directory(&paths.data_dir, paths.owns_data_dir)?;

    let lock = open_spawn_lock(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return wait_for_ready(&paths.socket, deadline, &lock_path, options.deadline).await;
        }
        Err(TryLockError::Error(source)) => {
            return Err(ProtocolError::new(
                ErrorCode::DaemonUnavailable,
                format!(
                    "failed to take the spawn lock at {}: {source}",
                    lock_path.display()
                ),
            ));
        }
    }

    // Winner: the lock is held for the whole spawn-and-ready wait below.
    if let Some(client) = probe_if_ready(&paths.socket, deadline).await? {
        return Ok(client);
    }

    let bin = resolve_daemon_bin(options)?;
    let log_path = paths.data_dir.join(DAEMON_LOG_FILE);
    let mut child = SpawnedChild::new(spawn_daemon(&bin, paths, &log_path)?);

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.code() != Some(crate::EXIT_ALREADY_RUNNING) {
                    return Err(exited_error(&status, &log_path));
                }
                // Another daemon won the instance lock; it is the one to wait
                // for, so keep polling the socket.
            }
            Ok(None) => {}
            Err(source) => {
                return Err(ProtocolError::new(
                    ErrorCode::DaemonUnavailable,
                    format!(
                        "failed to poll the spawned daemon at {}: {source}",
                        bin.display()
                    ),
                ));
            }
        }

        match remaining_budget(deadline) {
            Some(budget) => match probe_socket(&paths.socket, budget).await {
                Ok(Some(client)) => return Ok(client),
                Ok(None) => {}
                Err(error) => return Err(error),
            },
            None => return Err(deadline_error(&lock_path, options.deadline)),
        }

        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Waits, as a lock loser, for the winning client's daemon to accept clients.
///
/// Never spawns: a loser that started its own daemon would race the winner's.
async fn wait_for_ready(
    socket: &Path,
    deadline: Instant,
    lock_path: &Path,
    budget: Duration,
) -> Result<Client, ProtocolError> {
    loop {
        match remaining_budget(deadline) {
            Some(remaining) => {
                if let Some(client) = probe_socket(socket, remaining).await? {
                    return Ok(client);
                }
            }
            None => return Err(deadline_error(lock_path, budget)),
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Time left until `deadline`, or `None` once it has passed.
fn remaining_budget(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        None
    } else {
        Some(remaining)
    }
}

/// Probes the socket once if any budget remains before `deadline`.
async fn probe_if_ready(socket: &Path, deadline: Instant) -> Result<Option<Client>, ProtocolError> {
    match remaining_budget(deadline) {
        Some(budget) => probe_socket(socket, budget).await,
        None => Ok(None),
    }
}

/// Probes the socket once with a bounded handshake timeout.
///
/// A probe never holds a lock and never spawns; it only reports whether a
/// daemon is ready right now. A daemon that is merely not listening yet is
/// `Ok(None)` and worth polling again; any other failure, a version mismatch
/// above all, is returned so the caller stops waiting on a daemon it cannot
/// use.
async fn probe_socket(socket: &Path, budget: Duration) -> Result<Option<Client>, ProtocolError> {
    let timeout = budget.min(PROBE_TIMEOUT);
    match Client::connect_within(socket, timeout).await {
        Ok(client) => Ok(Some(client)),
        Err(error)
            if matches!(
                error.code,
                ErrorCode::DaemonUnavailable | ErrorCode::Timeout
            ) =>
        {
            trace!(%error, "spawn probe found no ready daemon yet");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Creates `path` recursively and restricts it to mode 0700 when appropriate.
///
/// A directory this call created is always restricted. An existing directory
/// belonging to the caller (not Tessik-owned) keeps whatever mode its owner
/// chose; a Tessik-owned one is restricted even if it already existed.
fn ensure_directory(path: &Path, owned: bool) -> Result<(), ProtocolError> {
    let existed = path.is_dir();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|source| {
            ProtocolError::new(
                ErrorCode::DaemonUnavailable,
                format!("failed to create directory {}: {source}", path.display()),
            )
        })?;

    if !existed || owned {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|source| {
            ProtocolError::new(
                ErrorCode::DaemonUnavailable,
                format!("failed to restrict directory {}: {source}", path.display()),
            )
        })?;
    }

    Ok(())
}

/// Opens and restricts the cross-process spawn lock file to mode 0600.
fn open_spawn_lock(path: &Path) -> Result<File, ProtocolError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|source| {
            ProtocolError::new(
                ErrorCode::DaemonUnavailable,
                format!(
                    "failed to open the spawn lock at {}: {source}",
                    path.display()
                ),
            )
        })?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| {
        ProtocolError::new(
            ErrorCode::DaemonUnavailable,
            format!(
                "failed to restrict the spawn lock at {}: {source}",
                path.display()
            ),
        )
    })?;
    Ok(file)
}

/// Resolves the daemon binary: option, then environment, then sibling, then
/// the first executable `tessikd` on `PATH`.
///
/// An explicitly named path is authoritative and never falls back, so a typo
/// or a broken install is reported instead of silently starting some other
/// daemon. The sibling candidate comes before `PATH` because a development
/// build's `tessikd` sits next to the `tessik` client and should pair with it.
fn resolve_daemon_bin(options: &SpawnOptions) -> Result<PathBuf, ProtocolError> {
    if let Some(path) = &options.daemon_bin {
        return require_executable(path, "--daemon-bin");
    }

    if let Some(value) = std::env::var_os(DAEMON_BIN_ENV).filter(|value| !value.is_empty()) {
        let path = PathBuf::from(value);
        return require_executable(&path, DAEMON_BIN_ENV);
    }

    if let Some(parent) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        let candidate = parent.join(DAEMON_BIN_NAME);
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }

    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(DAEMON_BIN_NAME);
            if is_executable(&candidate) {
                return Ok(candidate);
            }
        }
    }

    Err(missing_binary_error())
}

/// Accepts `path` only if it is an executable file, naming its source.
///
/// An explicitly named binary is terminal, so the message carries the same
/// remedy as a search that found nothing at all.
fn require_executable(path: &Path, source: &'static str) -> Result<PathBuf, ProtocolError> {
    if is_executable(path) {
        return Ok(path.to_path_buf());
    }
    Err(ProtocolError::with_data(
        ErrorCode::DaemonUnavailable,
        format!(
            "tessikd binary not found at {}, named by {source}: {}",
            path.display(),
            binary_remedy()
        ),
        json!({ "path": path.display().to_string(), "source": source }),
    ))
}

/// Whether `path` is a regular file with any execute bit set.
fn is_executable(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// Starts the daemon with a null stdin, owner-only log, and its own group.
///
/// The child must outlive this process, so it is not tied to the client's
/// stdio or process group; `process_group(0)` also keeps a terminal interrupt
/// aimed at the client from reaching the daemon.
fn spawn_daemon(
    bin: &Path,
    paths: &ResolvedPaths,
    log_path: &Path,
) -> Result<Child, ProtocolError> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log_path)
        .map_err(|source| {
            ProtocolError::new(
                ErrorCode::DaemonUnavailable,
                format!(
                    "failed to open the daemon log at {}: {source}",
                    log_path.display()
                ),
            )
        })?;
    fs::set_permissions(log_path, fs::Permissions::from_mode(0o600)).map_err(|source| {
        ProtocolError::new(
            ErrorCode::DaemonUnavailable,
            format!(
                "failed to restrict the daemon log at {}: {source}",
                log_path.display()
            ),
        )
    })?;
    let log_err = log.try_clone().map_err(|source| {
        ProtocolError::new(
            ErrorCode::DaemonUnavailable,
            format!(
                "failed to duplicate the daemon log at {}: {source}",
                log_path.display()
            ),
        )
    })?;

    Command::new(bin)
        .arg("--socket")
        .arg(&paths.socket)
        .arg("--data-dir")
        .arg(&paths.data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .process_group(0)
        .spawn()
        .map_err(|source| {
            ProtocolError::with_data(
                ErrorCode::DaemonUnavailable,
                format!("failed to spawn tessikd at {}: {source}", bin.display()),
                json!({
                    "path": bin.display().to_string(),
                    "log": log_path.display().to_string(),
                }),
            )
        })
}

/// The terminal error for a search that found no daemon binary at all.
fn missing_binary_error() -> ProtocolError {
    ProtocolError::with_data(
        ErrorCode::DaemonUnavailable,
        format!("tessikd binary not found: {}", binary_remedy()),
        json!({ "env": DAEMON_BIN_ENV, "name": DAEMON_BIN_NAME }),
    )
}

/// The remedy sentence shared by every "no usable binary" terminal error.
///
/// It names all three ways to supply a daemon so a caller reading stderr can
/// fix the install without consulting documentation.
fn binary_remedy() -> String {
    format!(
        "set {DAEMON_BIN_ENV}, pass --daemon-bin, put {DAEMON_BIN_NAME} next to \
         this executable, or add it to PATH"
    )
}

/// The terminal error for a wait that ran out of budget.
///
/// It names the spawn lock because that is the file a stuck client holds and
/// the first thing to inspect when a daemon never appears.
fn deadline_error(lock_path: &Path, budget: Duration) -> ProtocolError {
    ProtocolError::with_data(
        ErrorCode::DaemonUnavailable,
        format!(
            "the daemon did not become ready within {budget:?}; \
             waited on the spawn lock at {}",
            lock_path.display()
        ),
        json!({
            "lock": lock_path.display().to_string(),
            "deadline_ms": budget.as_millis() as u64,
        }),
    )
}

/// The terminal error for a spawned daemon that exited before it was ready.
fn exited_error(status: &ExitStatus, log_path: &Path) -> ProtocolError {
    ProtocolError::with_data(
        ErrorCode::DaemonUnavailable,
        format!(
            "the spawned daemon exited with {status} before accepting connections; \
             see {}",
            log_path.display()
        ),
        json!({
            "status": status.code(),
            "log": log_path.display().to_string(),
        }),
    )
}
