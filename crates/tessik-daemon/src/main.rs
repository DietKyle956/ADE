use clap::Parser;
use tessik_daemon::{Args, run};

#[tokio::main]
async fn main() {
    let args = Args::parse();
    if let Err(error) = run(args).await {
        eprintln!("tessikd: {error}");
        std::process::exit(1);
    }
}
