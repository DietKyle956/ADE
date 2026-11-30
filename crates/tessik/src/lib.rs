//! Tessik command-line client (walking skeleton).
//!
//! This build ships two commands. [`CliCommand::Version`] reports the local
//! client version and the contract version negotiated during the handshake
//! [`Client::connect`] completes. [`CliCommand::Paths`]
//! prints the socket and data-directory paths the client resolved, which makes
//! the precedence rules (flag, then environment, then XDG default) observable.
//! [`run`] holds the behavior so `main` stays a thin process shim that maps
//! errors to an exit code.

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use tessik_protocol::paths::{PathError, PathInputs, resolve, resolve_socket};
use tessik_protocol::{Client, ProtocolError};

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
            // Resolve only the socket: `version` needs the daemon socket and
            // must keep working when no data directory can be resolved.
            let socket = resolve_socket(cli.socket.as_deref(), &PathInputs::from_env())?;
            version(&socket.socket).await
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

/// Connects to `socket`, completing the contract handshake, and prints the
/// client version together with the negotiated contract version.
async fn version(socket: &Path) -> Result<(), CliError> {
    let client = Client::connect(socket).await?;
    let contract = client.version().clone();
    client.close().await?;

    println!("tessik {}", env!("CARGO_PKG_VERSION"));
    println!(
        "contract {} (protocol {}, min client {})",
        contract.semver, contract.protocol_major, contract.min_client_major
    );
    Ok(())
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
