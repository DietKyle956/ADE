//! Tessik command-line client (walking skeleton).
//!
//! This build ships one command, [`CliCommand::Version`], which reports the
//! local client version and the daemon's contract version. [`run`] holds the
//! behavior so `main` stays a thin process shim that maps errors to an exit
//! code.

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use tessik_protocol::{Client, ProtocolError};

/// Parsed command line for the `tessik` binary.
#[derive(Debug, Parser)]
#[command(name = "tessik", version, about = "Tessik command-line client")]
pub struct Cli {
    /// Unix socket path of the running daemon.
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    #[command(subcommand)]
    pub command: CliCommand,
}

/// Subcommands supported by this build.
#[derive(Debug, Subcommand)]
pub enum CliCommand {
    /// Print the client version and the daemon's contract version.
    Version,
}

/// Runs the parsed command line to completion.
///
/// `--version` is handled by clap during parsing and never reaches this
/// function, so it never contacts a daemon.
pub async fn run(cli: Cli) -> Result<(), CliError> {
    match cli.command {
        CliCommand::Version => {
            let socket = cli.socket.ok_or(CliError::MissingSocket)?;
            version(&socket).await
        }
    }
}

/// Connects to `socket`, reads `contract.version`, and prints both versions.
async fn version(socket: &Path) -> Result<(), CliError> {
    let mut client = Client::connect(socket).await?;
    let contract = client.contract_version().await?;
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
    /// The command needs a daemon socket but none was given.
    #[error("`version` requires --socket <PATH>")]
    MissingSocket,
    /// The daemon was unreachable or answered with a protocol error.
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
}
