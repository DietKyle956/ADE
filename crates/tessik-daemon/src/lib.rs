//! Tessik daemon library (walking skeleton).
//!
//! [`run`] owns the whole daemon lifecycle: it prepares the data directory,
//! binds the Unix socket, serves newline-delimited JSON requests, and shuts
//! down cleanly on `SIGTERM`/`SIGINT` while removing its socket file.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use tessik_protocol::{
    ContractVersion, ErrorCode, FrameError, Method, Request, Response, read_frame, write_frame,
};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;
use tokio::time::timeout;

/// How long in-flight connection tasks may keep running once shutdown begins.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Command-line arguments for the `tessikd` daemon.
#[derive(Debug, Parser)]
#[command(name = "tessikd", version, about = "Tessik agent daemon")]
pub struct Args {
    /// Unix socket path the daemon listens on.
    #[arg(long, value_name = "PATH")]
    pub socket: PathBuf,
    /// Directory holding daemon state.
    #[arg(long = "data-dir", value_name = "PATH")]
    pub data_dir: PathBuf,
}

/// Failures that can stop the daemon before it serves, or while it tears down.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// The data directory could not be created.
    #[error("failed to create data directory {path}: {source}")]
    DataDir {
        /// Directory that could not be created.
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
    tokio::fs::create_dir_all(&args.data_dir)
        .await
        .map_err(|source| DaemonError::DataDir {
            path: args.data_dir.clone(),
            source,
        })?;

    // Install shutdown handlers before binding: once the socket path exists a
    // signal must still reach the accept loop, otherwise the process could die
    // and leave the socket file behind.
    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|source| DaemonError::Signal { source })?;
    let mut sigint =
        signal(SignalKind::interrupt()).map_err(|source| DaemonError::Signal { source })?;

    let listener = UnixListener::bind(&args.socket).map_err(|source| DaemonError::Bind {
        path: args.socket.clone(),
        source,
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
                    eprintln!("tessikd: failed to accept a connection: {error}");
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

    remove_socket(&args.socket).await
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
                eprintln!("tessikd: closing connection: frame exceeds the 1 MiB limit");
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
                eprintln!("tessikd: connection read failed: {error}");
                break;
            }
        };

        let response = match serde_json::from_slice::<Request>(&frame) {
            Ok(request) => dispatch(&request),
            Err(error) => Response::parse_error(format!("malformed request: {error}")),
        };

        if let Err(error) = write_frame(&mut write_half, &response).await {
            eprintln!("tessikd: connection write failed: {error}");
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
