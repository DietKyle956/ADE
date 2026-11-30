//! Tessik daemon library (walking skeleton).
//!
//! [`run`] owns the whole daemon lifecycle: it prepares the data directory,
//! binds the Unix socket, serves newline-delimited JSON requests, and shuts
//! down cleanly on `SIGTERM`/`SIGINT` while removing its socket file.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use tessik_protocol::{
    ContractVersion, ErrorCode, FrameError, Method, PathInputs, Request, Response, init_logging,
    read_frame, resolve, write_frame,
};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::Instrument;

/// How long in-flight connection tasks may keep running once shutdown begins.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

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

/// Binds the socket, serves requests until a shutdown signal, then cleans up.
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
                    connections.spawn(serve_connection(stream));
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

    remove_socket(&paths.socket).await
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
async fn serve_connection(stream: UnixStream) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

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
                    let _ = write_frame(&mut write_half, &response).await;
                }
                break;
            }
            Err(error) => {
                tracing::warn!("connection read failed: {error}");
                break;
            }
        };

        let response = match serde_json::from_slice::<Request>(&frame) {
            Ok(request) => {
                let span = tracing::info_span!(
                    "request",
                    request_id = request.id,
                    method = %request.method,
                );
                async {
                    tracing::info!("handling request");
                    dispatch(&request)
                }
                .instrument(span)
                .await
            }
            Err(error) => Response::parse_error(format!("malformed request: {error}")),
        };

        if let Err(error) = write_frame(&mut write_half, &response).await {
            tracing::error!("connection write failed: {error}");
            break;
        }
    }

    let _ = write_half.shutdown().await;
}

/// Maps one decoded request to its response.
fn dispatch(request: &Request) -> Response {
    let Some(method) = Method::from_name(&request.method) else {
        return Response::error(
            Some(request.id),
            ErrorCode::UnknownMethod,
            format!("unknown method: {}", request.method),
        );
    };

    match method {
        Method::ContractVersion => {
            if !is_empty_object(&request.params) {
                return Response::error(
                    Some(request.id),
                    ErrorCode::InvalidParams,
                    "contract.version takes no parameters",
                );
            }
            match serde_json::to_value(ContractVersion::current()) {
                Ok(result) => Response::success(request.id, result),
                Err(error) => Response::error(
                    Some(request.id),
                    ErrorCode::Internal,
                    format!("failed to serialize contract version: {error}"),
                ),
            }
        }
        other => Response::error(
            Some(request.id),
            ErrorCode::UnknownMethod,
            format!("method is not available yet: {}", other.as_str()),
        ),
    }
}

/// Returns whether `params` is a JSON object with no members.
fn is_empty_object(params: &serde_json::Value) -> bool {
    matches!(params, serde_json::Value::Object(map) if map.is_empty())
}
