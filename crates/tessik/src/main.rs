use std::process::ExitCode;

use clap::Parser;
use tessik::{Cli, run};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tessik: {error}");
            ExitCode::FAILURE
        }
    }
}
