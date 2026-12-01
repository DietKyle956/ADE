use clap::Parser;
use tessik_daemon::{Args, DaemonError, EXIT_ALREADY_RUNNING, run};

#[tokio::main]
async fn main() {
    let args = Args::parse();
    if let Err(error) = run(args).await {
        eprintln!("tessikd: {error}");
        let status = match error {
            DaemonError::AlreadyRunning { .. } => EXIT_ALREADY_RUNNING,
            _ => 1,
        };
        std::process::exit(status);
    }
}
