//! Tessik daemon library.
//!
//! [`run`] owns the whole daemon lifecycle: it prepares the runtime and data
//! directories, takes a process-lifetime instance lock, recovers from a stale
//! socket left behind by a killed daemon, publishes its pid, binds the Unix
//! socket, serves newline-delimited JSON requests, and shuts down cleanly on
//! `SIGTERM`/`SIGINT` while removing its socket and pid file. The instance
//! lock file intentionally stays on disk so a later run can reuse it, and the
//! advisory lock is released when the process exits.

/// Workspace configuration model, loading, and validation.
pub mod config;

/// Container runtime detection, invocation, and lifecycle driver.
pub mod runtime;

/// Session provisioning, readiness, log capture, and teardown.
pub mod session;

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clap::Parser;
use serde::Serialize;
use serde_json::{Value, json};
use tessik_protocol::paths::{INSTANCE_LOCK_FILE, PID_FILE};
use tessik_protocol::tools::SESSION_CREATE_TOOL;
use tessik_protocol::{
    ContractVersion, ContractVersionParams, ErrorCode, ExecParams, FrameError, INVALID_ARGUMENTS,
    Method, NOT_IMPLEMENTED, Outcome, PathInputs, Request, Response, ServiceRestartParams,
    SessionCreateParams, SessionEndParams, ToolCallParams, ToolError, UNKNOWN_TOOL, find_tool,
    init_logging, read_frame, resolve, tools, write_frame,
};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::Instrument;

use crate::runtime::{DetectionConfig, RuntimeHandle};
use crate::session::Sessions;

/// How long in-flight connection tasks may keep running once shutdown begins.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Most requests one connection may have in flight at a time.
///
/// The same value bounds the response queue feeding the connection writer, so
/// a slow client applies backpressure to its own reader instead of buffering
/// unbounded work.
const MAX_IN_FLIGHT: usize = 128;

/// Process exit status used when another daemon already owns the runtime
/// directory's instance lock.
///
/// Mirrors the protocol constant so clients and daemons agree on one value.
pub const EXIT_ALREADY_RUNNING: i32 = tessik_protocol::EXIT_ALREADY_RUNNING;

/// State every connection shares for the life of the daemon.
///
/// Each connection holds its own `Arc` to the same value, so a Session created
/// on one connection is visible to the others. The session store owns its own
/// locking, so this state adds none.
struct DaemonState {
    /// Session lifecycle service behind `session.create`, `session.end`, and
    /// the `exec` and `service_restart` Tools.
    sessions: Sessions,
}

/// Command-line arguments for the `tessikd` daemon.
#[derive(Debug, Parser)]
#[command(name = "tessikd", version, about = "Tessik agent daemon")]
pub struct Args {
    /// Unix socket path; defaults to the per-user runtime directory.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Directory holding daemon state; defaults to the per-user data directory.
    #[arg(long = "data-dir", value_name = "PATH")]
    pub data_dir: Option<PathBuf>,
}

/// Failures that can stop the daemon before it serves, or while it tears down.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// The socket or data location could not be resolved.
    #[error(transparent)]
    Path(#[from] tessik_protocol::PathError),
    /// The runtime directory could not be created.
    #[error("failed to create runtime directory {path}: {source}")]
    RuntimeDir {
        /// Directory that could not be created.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The runtime directory could not be restricted to its owner.
    #[error("failed to set runtime directory {path} to mode 0700: {source}")]
    RuntimeDirMode {
        /// Directory that could not be restricted.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The data directory could not be created.
    #[error("failed to create data directory {path}: {source}")]
    DataDir {
        /// Directory that could not be created.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The data directory could not be restricted to its owner.
    #[error("failed to set data directory {path} to mode 0700: {source}")]
    DataDirMode {
        /// Directory that could not be restricted.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// Another daemon already owns the runtime directory's instance lock.
    #[error(
        "another tessikd instance is already running and owns the instance lock {lock} for \
         runtime directory {runtime_dir}; refusing to start on socket {socket}"
    )]
    AlreadyRunning {
        /// Socket the refused daemon was asked to serve.
        socket: PathBuf,
        /// Runtime directory holding the lock.
        runtime_dir: PathBuf,
        /// Instance lock file owned by the running daemon.
        lock: PathBuf,
    },
    /// The instance lock file could not be opened.
    #[error("failed to open instance lock {path}: {source}")]
    LockOpen {
        /// Lock file that could not be opened.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The instance lock file could not be restricted to its owner.
    #[error("failed to set instance lock {path} to mode 0600: {source}")]
    LockMode {
        /// Lock file that could not be restricted.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The instance lock could not be taken.
    #[error("failed to lock instance lock {path}: {source}")]
    Lock {
        /// Lock file that could not be locked.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The socket path exists but does not name a Unix socket.
    #[error(
        "failed to bind Unix socket {path}: the path already exists and is not a Unix socket, \
         so it was left untouched"
    )]
    SocketNotSocket {
        /// Offending path.
        path: PathBuf,
    },
    /// Another process already serves the socket path.
    #[error("socket path {path} is already served by a live listener; refusing to remove it")]
    SocketLive {
        /// Offending path.
        path: PathBuf,
    },
    /// The existing socket path could not be inspected.
    #[error("failed to probe existing socket path {path}: {source}")]
    SocketProbe {
        /// Socket path that could not be probed.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The stale socket file could not be removed.
    #[error("failed to remove stale socket {path}: {source}")]
    StaleSocket {
        /// Socket path that could not be removed.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The pid file could not be published.
    #[error("failed to write pid file {path}: {source}")]
    PidFile {
        /// Pid file that could not be written.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The pid file could not be removed during shutdown.
    #[error("failed to remove pid file {path}: {source}")]
    PidRemove {
        /// Pid file that could not be removed.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The listening socket could not be bound.
    #[error("failed to bind Unix socket {path}: {source}")]
    Bind {
        /// Socket path that could not be bound.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The listening socket could not be restricted to its owner.
    #[error("failed to set Unix socket {path} to mode 0600: {source}")]
    SocketMode {
        /// Socket path that could not be restricted.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The shutdown signal handlers could not be installed.
    #[error("failed to install shutdown signal handlers: {source}")]
    Signal {
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
    /// The listening socket file could not be removed during shutdown.
    #[error("failed to remove Unix socket {path}: {source}")]
    RemoveSocket {
        /// Socket path that could not be removed.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },
}

/// Acquires the instance lock, recovers a stale socket, publishes the pid,
/// binds the socket, serves requests until a shutdown signal, then cleans up.
///
/// The order matters to an operator: the instance lock is taken before any
/// other runtime file is touched, so a second daemon exits without disturbing
/// the first one; the stale socket is cleared only after the lock proves no
/// other instance owns it; and the pid file is written before the socket
/// exists, so a published pid always names a process that is about to serve.
pub async fn run(args: Args) -> Result<(), DaemonError> {
    init_logging();

    let paths = resolve(
        args.socket.as_deref(),
        args.data_dir.as_deref(),
        &PathInputs::from_env(),
    )?;

    prepare_directory(
        &paths.runtime_dir,
        paths.owns_runtime_dir,
        DirectoryKind::Runtime,
    )?;
    prepare_directory(&paths.data_dir, paths.owns_data_dir, DirectoryKind::Data)?;

    // The session store only records this directory, so it is built after the
    // directory exists and before any connection can reach it.
    let state = Arc::new(DaemonState {
        sessions: Sessions::new(
            RuntimeHandle::new(DetectionConfig::default()),
            paths.data_dir.clone(),
        ),
    });

    // Held until `run` returns, which releases the advisory lock. The lock
    // file itself stays on disk so the next instance can reuse it.
    let _instance_lock = acquire_instance_lock(&paths.runtime_dir, &paths.socket)?;

    // A socket left behind by a killed daemon is stale and gets removed; a
    // regular file or a live foreign listener is reported and preserved.
    ensure_socket_available(&paths.socket)?;

    // Declared after the lock so a normal return drops the pid file first and
    // releases the lock last.
    let pid_file = PidFile::write(&paths.runtime_dir)?;

    // Install shutdown handlers before binding: once the socket path exists a
    // signal must still reach the accept loop, otherwise the process could die
    // and leave the socket file behind.
    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|source| DaemonError::Signal { source })?;
    let mut sigint =
        signal(SignalKind::interrupt()).map_err(|source| DaemonError::Signal { source })?;

    let listener = UnixListener::bind(&paths.socket).map_err(|source| DaemonError::Bind {
        path: paths.socket.clone(),
        source,
    })?;
    fs::set_permissions(&paths.socket, fs::Permissions::from_mode(0o600)).map_err(|source| {
        // This socket file is ours and must not outlive a failed `run`, or the
        // next instance would have to recover it as stale. Best effort: the
        // original failure is the one worth reporting.
        let _ = fs::remove_file(&paths.socket);
        DaemonError::SocketMode {
            path: paths.socket.clone(),
            source,
        }
    })?;

    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(serve_connection(stream, Arc::clone(&state)));
                }
                Err(error) => {
                    tracing::error!("failed to accept a connection: {error}");
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    drop(listener);

    let drain = async { while connections.join_next().await.is_some() {} };
    if timeout(DRAIN_TIMEOUT, drain).await.is_err() {
        connections.shutdown().await;
    }

    remove_socket(&paths.socket).await?;
    pid_file.remove()?;

    Ok(())
}

/// Holds the process-lifetime advisory lock on the instance lock file.
///
/// Dropping the guard closes the file, which releases the lock. The lock file
/// itself is deliberately not removed, so a later instance can reuse it and
/// the lock remains atomic across restarts.
struct InstanceLock {
    /// Open lock file; closing it releases the advisory lock.
    _file: File,
}

/// Opens and exclusively locks `runtime_dir`'s instance lock file.
///
/// The lock is non-blocking: a second daemon is refused immediately with
/// [`DaemonError::AlreadyRunning`] instead of waiting for the first to exit.
fn acquire_instance_lock(runtime_dir: &Path, socket: &Path) -> Result<InstanceLock, DaemonError> {
    let path = runtime_dir.join(INSTANCE_LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|source| DaemonError::LockOpen {
            path: path.clone(),
            source,
        })?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|source| {
        DaemonError::LockMode {
            path: path.clone(),
            source,
        }
    })?;

    match file.try_lock() {
        Ok(()) => Ok(InstanceLock { _file: file }),
        Err(TryLockError::WouldBlock) => Err(DaemonError::AlreadyRunning {
            socket: socket.to_path_buf(),
            runtime_dir: runtime_dir.to_path_buf(),
            lock: path,
        }),
        Err(TryLockError::Error(source)) => Err(DaemonError::Lock { path, source }),
    }
}

/// Ensures `socket` is free, removing a socket left by a dead daemon.
///
/// Anything that is not a Unix socket is reported and left untouched, and so
/// is a socket someone still listens on; only a socket that refuses
/// connections (its owner is gone) is unlinked.
fn ensure_socket_available(socket: &Path) -> Result<(), DaemonError> {
    let metadata = match fs::symlink_metadata(socket) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(DaemonError::SocketProbe {
                path: socket.to_path_buf(),
                source,
            });
        }
    };

    if !metadata.file_type().is_socket() {
        return Err(DaemonError::SocketNotSocket {
            path: socket.to_path_buf(),
        });
    }

    match StdUnixStream::connect(socket) {
        Ok(_) => Err(DaemonError::SocketLive {
            path: socket.to_path_buf(),
        }),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            match fs::remove_file(socket) {
                Ok(()) => Ok(()),
                // The owner vanished between the probe and the unlink.
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(source) => Err(DaemonError::StaleSocket {
                    path: socket.to_path_buf(),
                    source,
                }),
            }
        }
        Err(source) => Err(DaemonError::SocketProbe {
            path: socket.to_path_buf(),
            source,
        }),
    }
}

/// Owns the published pid file, removing it on drop unless disarmed.
struct PidFile {
    /// Target pid file path.
    path: PathBuf,
    /// Whether dropping the guard should still remove the file.
    armed: bool,
}

impl PidFile {
    /// Atomically publishes the current process id in `runtime_dir`.
    ///
    /// The content is written to a same-directory temp file, synced, restricted
    /// to its owner, and only then renamed over the target, so a reader never
    /// observes a partially written pid.
    fn write(runtime_dir: &Path) -> Result<Self, DaemonError> {
        let path = runtime_dir.join(PID_FILE);
        let temp_path = runtime_dir.join(format!("{PID_FILE}.{}.tmp", process::id()));

        let written = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp_path)?;
            file.write_all(format!("{}\n", process::id()).as_bytes())?;
            file.sync_all()?;
            fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600))?;
            drop(file);
            fs::rename(&temp_path, &path)
        })();

        written.map_err(|source| {
            // Leave no half-written temp file behind on failure.
            let _ = fs::remove_file(&temp_path);
            DaemonError::PidFile {
                path: path.clone(),
                source,
            }
        })?;

        Ok(Self { path, armed: true })
    }

    /// Removes the pid file now and disarms the guard.
    fn remove(mut self) -> Result<(), DaemonError> {
        match fs::remove_file(&self.path) {
            Ok(()) => {
                self.armed = false;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.armed = false;
                Ok(())
            }
            Err(source) => Err(DaemonError::PidRemove {
                path: self.path.clone(),
                source,
            }),
        }
    }
}

impl Drop for PidFile {
    /// Removes the pid file best-effort if shutdown never reached [`Self::remove`].
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Which directory a preparation failure belongs to, so errors name it.
#[derive(Debug, Clone, Copy)]
enum DirectoryKind {
    /// The runtime directory that holds the socket.
    Runtime,
    /// The persistent data directory.
    Data,
}

impl DirectoryKind {
    /// Builds the failure reported when the directory cannot be created.
    fn creation_error(self, path: &Path, source: io::Error) -> DaemonError {
        match self {
            Self::Runtime => DaemonError::RuntimeDir {
                path: path.to_path_buf(),
                source,
            },
            Self::Data => DaemonError::DataDir {
                path: path.to_path_buf(),
                source,
            },
        }
    }

    /// Builds the failure reported when the mode cannot be applied.
    fn mode_error(self, path: &Path, source: io::Error) -> DaemonError {
        match self {
            Self::Runtime => DaemonError::RuntimeDirMode {
                path: path.to_path_buf(),
                source,
            },
            Self::Data => DaemonError::DataDirMode {
                path: path.to_path_buf(),
                source,
            },
        }
    }
}

/// Creates `path` recursively and restricts it to mode 0700.
///
/// Directories Tessik owns are always restricted, as is any directory this
/// call had to create. An existing caller-supplied directory keeps whatever
/// mode its owner chose.
fn prepare_directory(path: &Path, owned: bool, kind: DirectoryKind) -> Result<(), DaemonError> {
    let existed = path.is_dir();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|source| kind.creation_error(path, source))?;

    if !existed || owned {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|source| kind.mode_error(path, source))?;
    }

    Ok(())
}

/// Removes the socket file, tolerating one that is already gone.
async fn remove_socket(path: &Path) -> Result<(), DaemonError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(DaemonError::RemoveSocket {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Serves one client until it disconnects or the connection fails.
///
/// The read half stays on this task and never writes; one writer task owns the
/// write half and drains a bounded queue of responses. Known non-handshake
/// methods are dispatched on their own tasks, each holding one in-flight
/// permit, so a connection can pipeline requests while responses are written
/// as they complete and correlated by id. Every request reaches the same
/// [`DaemonState`], so Sessions are shared across connections.
async fn serve_connection(stream: UnixStream, state: Arc<DaemonState>) {
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let (responses, queued) = mpsc::channel::<Response>(MAX_IN_FLIGHT);
    let writer = tokio::spawn(write_responses(write_half, queued));
    let negotiated = Arc::new(AtomicBool::new(false));
    let permits = Arc::new(Semaphore::new(MAX_IN_FLIGHT));

    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(FrameError::TooLarge { recovered_id }) => {
                tracing::warn!("closing connection: frame exceeds the 1 MiB limit");
                if let Some(id) = recovered_id {
                    let response = Response::error(
                        Some(id),
                        ErrorCode::FrameTooLarge,
                        "frame exceeds the 1 MiB limit",
                    );
                    let _ = responses.send(response).await;
                }
                break;
            }
            Err(error) => {
                tracing::warn!("connection read failed: {error}");
                break;
            }
        };

        let request = match serde_json::from_slice::<Request>(&frame) {
            Ok(request) => request,
            Err(error) => {
                let response = Response::parse_error(format!("malformed request: {error}"));
                if responses.send(response).await.is_err() {
                    break;
                }
                continue;
            }
        };

        let span = tracing::info_span!(
            "request",
            request_id = request.id,
            method = %request.method,
        );

        let method = Method::from_name(&request.method);

        match method {
            // The handshake writes the connection state and unknown methods
            // ignore it, so both are answered inline on the reader task. Doing
            // the handshake here, before the next frame is even read, makes a
            // pipelined handshake deterministic: every later frame on this
            // connection is handled after the flag was set.
            Some(Method::ContractVersion) | None => {
                let response = async {
                    tracing::info!("handling request");
                    match method {
                        Some(Method::ContractVersion) => {
                            negotiate(&request, &negotiated, &state).await
                        }
                        _ => dispatch(&request, false, &state).await,
                    }
                }
                .instrument(span)
                .await;
                if responses.send(response).await.is_err() {
                    break;
                }
            }
            Some(_) => {
                // Snapshot the negotiation state where the frame was read, not
                // where its task happens to run: a later handshake frame must
                // not retroactively negotiate a frame that arrived before it.
                let snapshot = negotiated.load(Ordering::Acquire);
                let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
                    break;
                };
                let responses = responses.clone();
                let state = Arc::clone(&state);
                tokio::spawn(
                    async move {
                        tracing::info!("handling request");
                        let response = dispatch(&request, snapshot, &state).await;
                        let _ = responses.send(response).await;
                        drop(permit);
                    }
                    .instrument(span),
                );
            }
        }
    }

    // Closing this sender lets the writer drain everything already dispatched,
    // including responses owned by tasks spawned above, before it shuts down.
    drop(responses);
    if writer.await.is_err() {
        tracing::error!("connection writer task failed");
    }
}

/// Writes queued responses until the queue closes, then shuts the socket down.
async fn write_responses(mut write_half: OwnedWriteHalf, mut queued: mpsc::Receiver<Response>) {
    while let Some(response) = queued.recv().await {
        if let Err(error) = write_frame(&mut write_half, &response).await {
            tracing::error!("connection write failed: {error}");
            break;
        }
    }

    let _ = write_half.shutdown().await;
}

/// Maps one decoded request to its response for the given negotiation state.
///
/// Validation follows the contract order: method lookup, then the negotiation
/// check, then params. Unknown methods stay `unknown_method` whether or not the
/// connection has negotiated. The handshake envelope is produced here too so
/// every decoded request has exactly one mapping site; the state transition
/// itself belongs to [`negotiate`]. The session methods are awaited on this
/// task, so their response arrives through the same queue as every other one.
async fn dispatch(request: &Request, negotiated: bool, state: &DaemonState) -> Response {
    let Some(method) = Method::from_name(&request.method) else {
        return Response::error(
            Some(request.id),
            ErrorCode::UnknownMethod,
            format!("unknown method: {}", request.method),
        );
    };

    if method != Method::ContractVersion && !negotiated {
        return Response::error_with_data(
            Some(request.id),
            ErrorCode::VersionMismatch,
            "contract.version must be negotiated first",
            ContractVersion::current().mismatch_data(),
        );
    }

    match method {
        Method::ContractVersion => handshake_response(request),
        Method::ToolsList => tools_list(request.id),
        Method::ToolsCall => tools_call(request, state).await,
        Method::SessionCreate => session_create(request, state).await,
        Method::SessionEnd => session_end(request, state).await,
        other => not_implemented(request.id, other),
    }
}

/// Handles the `contract.version` handshake, including a repeat on an already
/// negotiated connection, and is the only writer of the negotiation flag.
async fn negotiate(request: &Request, negotiated: &AtomicBool, state: &DaemonState) -> Response {
    let response = dispatch(request, negotiated.load(Ordering::Acquire), state).await;
    // Only an accepted handshake unlocks the connection; a refused or
    // malformed one leaves the state untouched.
    if response.error.is_none() {
        negotiated.store(true, Ordering::Release);
    }
    response
}

/// Builds the handshake envelope without touching connection state.
fn handshake_response(request: &Request) -> Response {
    let params: ContractVersionParams = match serde_json::from_value(request.params.clone()) {
        Ok(params) => params,
        Err(error) => {
            return Response::error(
                Some(request.id),
                ErrorCode::InvalidParams,
                format!("contract.version requires an integer client_protocol_major: {error}"),
            );
        }
    };

    let version = ContractVersion::current();
    if !version.accepts_client_major(params.client_protocol_major) {
        return Response::error_with_data(
            Some(request.id),
            ErrorCode::VersionMismatch,
            format!(
                "client protocol major {} is outside {}..={}",
                params.client_protocol_major, version.min_client_major, version.protocol_major
            ),
            version.mismatch_data(),
        );
    }

    match serde_json::to_value(Outcome::ok(version)) {
        Ok(result) => Response::success(request.id, result),
        Err(error) => Response::error(
            Some(request.id),
            ErrorCode::Internal,
            format!("failed to serialize contract version: {error}"),
        ),
    }
}

/// Returns the result envelope for a known method whose Feature has not landed.
fn not_implemented(id: u64, method: Method) -> Response {
    let outcome = Outcome::<Value>::error(ToolError::new(
        NOT_IMPLEMENTED,
        format!(
            "method {} is not implemented in this build",
            method.as_str()
        ),
    ));
    tool_envelope(id, method, outcome)
}

/// Returns the catalog as the `tools.list` result envelope.
///
/// The catalog is static and needs no Session, so this never consults
/// connection state and never fails on the protocol channel.
fn tools_list(id: u64) -> Response {
    tool_envelope(
        id,
        Method::ToolsList,
        Outcome::ok(json!({ "tools": tools() })),
    )
}

/// Decodes `session.create` params and provisions a Session.
///
/// A params payload that is not `{workspace, name?}` fails on the protocol
/// channel; every failure after that is a domain failure from the session
/// store, which already reports `invalid_config`, `runtime_unavailable`,
/// `provision_failed`, and `setup_failed` with their own data.
async fn session_create(request: &Request, state: &DaemonState) -> Response {
    let params: SessionCreateParams = match serde_json::from_value(request.params.clone()) {
        Ok(params) => params,
        Err(error) => {
            return Response::error(
                Some(request.id),
                ErrorCode::InvalidParams,
                format!("session.create requires a workspace path and optional name: {error}"),
            );
        }
    };

    typed_envelope(
        request.id,
        Method::SessionCreate,
        state.sessions.create(&params).await,
    )
}

/// Decodes `session.end` params and ends the Session it names.
///
/// Ending an unknown id is not a protocol error: the session store answers
/// `ok` with an `ended` result and no Workspace, matching the contract.
async fn session_end(request: &Request, state: &DaemonState) -> Response {
    let params: SessionEndParams = match serde_json::from_value(request.params.clone()) {
        Ok(params) => params,
        Err(error) => {
            return Response::error(
                Some(request.id),
                ErrorCode::InvalidParams,
                format!("session.end requires a UUID session_id: {error}"),
            );
        }
    };

    typed_envelope(
        request.id,
        Method::SessionEnd,
        state.sessions.end(&params).await,
    )
}

/// Serializes a typed outcome as the JSON-RPC result of a method.
///
/// Session methods carry `SessionData` and `exec` carries `ExecData`,
/// neither of which is a free-form [`Value`], so this mirrors
/// [`tool_envelope`] for those concrete payloads instead of converting through
/// JSON twice.
fn typed_envelope<T: Serialize>(id: u64, method: Method, outcome: Outcome<T>) -> Response {
    match serde_json::to_value(outcome) {
        Ok(result) => Response::success(id, result),
        Err(error) => Response::error(
            Some(id),
            ErrorCode::Internal,
            format!(
                "failed to serialize the {} outcome: {error}",
                method.as_str()
            ),
        ),
    }
}

/// Validates a `tools.call` request and routes it to its Tool.
///
/// The order is part of the contract: params, then the Tool lookup, then the
/// session rule, then `session_end` (which ends even an unknown id), then the
/// session lookup every other Session-taking Tool needs, and only then the Tool
/// handler, so an unknown Tool reports `unknown_tool` even when its Session is
/// also unknown. `session_end`, `exec`, and `service_restart` are the landed
/// Session-taking Tools; the rest report `not_implemented`.
async fn tools_call(request: &Request, state: &DaemonState) -> Response {
    let params = match ToolCallParams::from_value(request.params.clone()) {
        Ok(params) => params,
        Err(error) => return Response::error(Some(request.id), ErrorCode::InvalidParams, error),
    };

    let Some(tool) = find_tool(&params.name) else {
        return domain_error(
            request.id,
            Method::ToolsCall,
            ToolError::with_data(
                UNKNOWN_TOOL,
                format!("unknown tool: {}", params.name),
                json!({ "tool": params.name }),
            ),
        );
    };

    if tool.requires_session() {
        let Some(session_id) = params.session_id else {
            return Response::error(
                Some(request.id),
                ErrorCode::InvalidParams,
                format!("tool {} requires a session_id", tool.name),
            );
        };
        // `session_end` ends even an unknown id, so it reaches the store
        // before the session lookup instead of reporting `unknown_session`.
        if tool.name == "session_end" {
            let params = SessionEndParams { session_id };
            return typed_envelope(
                request.id,
                Method::ToolsCall,
                state.sessions.end(&params).await,
            );
        }
        if !state.sessions.exists(&session_id) {
            return domain_error(
                request.id,
                Method::ToolsCall,
                session::unknown_session(session_id),
            );
        }
        if tool.name == "exec" {
            let exec = match ExecParams::from_arguments(&params.arguments) {
                Ok(exec) => exec,
                Err(error) => {
                    return domain_error(
                        request.id,
                        Method::ToolsCall,
                        ToolError::with_data(INVALID_ARGUMENTS, error.to_string(), error.data()),
                    );
                }
            };
            return typed_envelope(
                request.id,
                Method::ToolsCall,
                state.sessions.exec(session_id, &exec).await,
            );
        }
        if tool.name == "service_restart" {
            let restart = match ServiceRestartParams::from_arguments(&params.arguments) {
                Ok(restart) => restart,
                Err(error) => {
                    return domain_error(
                        request.id,
                        Method::ToolsCall,
                        ToolError::with_data(INVALID_ARGUMENTS, error.to_string(), error.data()),
                    );
                }
            };
            return typed_envelope(
                request.id,
                Method::ToolsCall,
                state.sessions.restart(session_id, &restart).await,
            );
        }
        return tool_not_implemented(request.id, tool.name);
    }

    // `session_create` opens its own Session, so a caller-supplied one cannot
    // be honoured.
    if params.session_id.is_some() {
        return Response::error(
            Some(request.id),
            ErrorCode::InvalidParams,
            format!("tool {} does not accept a session_id", tool.name),
        );
    }

    if tool.name != SESSION_CREATE_TOOL {
        return tool_not_implemented(request.id, tool.name);
    }

    let create: SessionCreateParams = match serde_json::from_value(params.arguments.clone()) {
        Ok(params) => params,
        Err(error) => {
            return Response::error(
                Some(request.id),
                ErrorCode::InvalidParams,
                format!(
                    "tool {} requires a workspace path and optional name: {error}",
                    tool.name
                ),
            );
        }
    };

    typed_envelope(
        request.id,
        Method::ToolsCall,
        state.sessions.create(&create).await,
    )
}

/// Serializes a domain envelope as the JSON-RPC result of a method.
///
/// Methods answer with an envelope rather than a protocol error, so this is the
/// single construction site for the method and Tool domain envelopes produced
/// through this helper; the handshake builds its own success and protocol error
/// envelopes.
fn tool_envelope(id: u64, method: Method, outcome: Outcome<Value>) -> Response {
    match serde_json::to_value(outcome) {
        Ok(result) => Response::success(id, result),
        Err(error) => Response::error(
            Some(id),
            ErrorCode::Internal,
            format!(
                "failed to serialize the {} outcome: {error}",
                method.as_str()
            ),
        ),
    }
}

/// Builds the `error` envelope for one domain failure.
fn domain_error(id: u64, method: Method, error: ToolError) -> Response {
    tool_envelope(id, method, Outcome::error(error))
}

/// Reports a Tool that exists but whose Feature has not landed.
fn tool_not_implemented(id: u64, tool: &str) -> Response {
    domain_error(
        id,
        Method::ToolsCall,
        ToolError::new(
            NOT_IMPLEMENTED,
            format!("tool {tool} is not implemented in this build"),
        ),
    )
}
