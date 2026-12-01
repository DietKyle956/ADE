//! Tessik command-line client (walking skeleton).
//!
//! This build ships two commands. [`CliCommand::Version`] reports the local
//! client version and the contract version negotiated during the handshake
//! [`Client::connect`] completes; when no daemon is running it connects to or
//! auto-spawns one. [`CliCommand::Paths`] prints the socket and data-directory
//! paths the client resolved without contacting a daemon, which makes the
//! precedence rules (flag, then environment, then XDG default) observable.
//! [`run`] holds the behavior so `main` stays a thin process shim that maps
//! errors to an exit code.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use tessik_protocol::paths::{PathError, PathInputs, resolve, resolve_data_dir, resolve_socket};
use tessik_protocol::{
    Client, DataPath, ErrorCode, ProtocolError, ResolvedPaths, SocketPath, SpawnOptions,
    connect_or_spawn,
};

/// Parsed command line for the `tessik` binary.
#[derive(Debug, Parser)]
#[command(name = "tessik", version, about = "Tessik command-line client")]
pub struct Cli {
    /// Unix socket path of the running daemon.
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Directory holding daemon state.
    #[arg(long = "data-dir", global = true, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,
    /// Path to the tessikd binary used when auto-spawning.
    #[arg(long = "daemon-bin", global = true, value_name = "PATH")]
    pub daemon_bin: Option<PathBuf>,
    #[command(subcommand)]
    pub command: CliCommand,
}

/// Subcommands supported by this build.
#[derive(Debug, Subcommand)]
pub enum CliCommand {
    /// Print the client version and the daemon's contract version.
    Version,
    /// Print the resolved socket and data-directory paths.
    Paths,
}

/// Runs the parsed command line to completion.
///
/// `--version` is handled by clap during parsing and never reaches this
/// function, so it never contacts a daemon.
pub async fn run(cli: Cli) -> Result<(), CliError> {
    match cli.command {
        CliCommand::Version => {
            // Resolve only the socket first: `version` must keep working
            // against a live daemon when no data directory can be resolved.
            let socket = resolve_socket(cli.socket.as_deref(), &PathInputs::from_env())?;
            let client = match Client::connect(&socket.socket).await {
                Ok(client) => client,
                Err(error) if error.code == ErrorCode::DaemonUnavailable => {
                    // No daemon is listening; resolving the data directory is
                    // only needed to spawn one.
                    let data = resolve_data_dir(cli.data_dir.as_deref(), &PathInputs::from_env())?;
                    let SocketPath {
                        socket,
                        runtime_dir,
                        owns_runtime_dir,
                    } = socket;
                    let DataPath {
                        data_dir,
                        owns_data_dir,
                    } = data;
                    let paths = ResolvedPaths {
                        socket,
                        runtime_dir,
                        data_dir,
                        owns_runtime_dir,
                        owns_data_dir,
                    };
                    let options = SpawnOptions {
                        daemon_bin: cli.daemon_bin.clone(),
                        ..Default::default()
                    };
                    connect_or_spawn(&paths, &options).await?
                }
                Err(error) => return Err(error.into()),
            };
            let contract = client.version().clone();
            client.close().await;

            println!("tessik {}", env!("CARGO_PKG_VERSION"));
            println!(
                "contract {} (protocol {}, min client {})",
                contract.semver, contract.protocol_major, contract.min_client_major
            );
            Ok(())
        }
        CliCommand::Paths => {
            let paths = resolve(
                cli.socket.as_deref(),
                cli.data_dir.as_deref(),
                &PathInputs::from_env(),
            )?;
            println!("socket {}", paths.socket.display());
            println!("data-dir {}", paths.data_dir.display());
            Ok(())
        }
    }
}

/// Failures [`run`] reports to the process shim.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// The socket or data-directory path could not be resolved.
    #[error(transparent)]
    Paths(#[from] PathError),
    /// The daemon was unreachable or answered with a protocol error.
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
}
