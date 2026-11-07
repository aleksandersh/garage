mod keyboard;
mod metadata;
mod server;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use autopilot_common::StorageConfig;
use autopilot_storage::Storage;
use autopilot_workflow::Workflow;
use clap::{Parser, value_parser};

use crate::server::Server;

#[derive(Debug, Parser)]
#[command(
    name = "aps",
    about = "Run active tasks through the steps of a workflow with Claude"
)]
struct Cli {
    #[arg(
        long,
        value_parser = value_parser!(u64).range(1..),
        default_value_t = 10,
        help = "Seconds to wait before checking for tasks again when there is nothing to run"
    )]
    interval: u64,
    #[arg(
        long,
        default_value = "autopilot_workflow.toml",
        help = "Path to the workflow TOML file"
    )]
    workflow: PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .without_time()
        .with_target(false)
        .with_level(false)
        .init();
    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let message = format!("{err:#}");
            eprintln!("error: {}", message.trim_end());
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let workflow = Workflow::load(&cli.workflow)?;
    let config = StorageConfig::from_env()?;
    let storage = Storage::connect(&config).await?;
    let server = Server::new(workflow, storage, Duration::from_secs(cli.interval));
    server.run().await
}
