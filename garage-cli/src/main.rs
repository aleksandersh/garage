mod keyboard;
mod output;
mod stop;
mod storage;

use std::env::{self, VarError};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use garage_common::{NewProject, ProjectFilter, StorageConfig};
use garage_runner::RunnerConfig;
use garage_storage::Storage;

use crate::output::{ProjectJson, TaskJson, print_json};
use crate::storage::{ProjectCommand, TaskCommand};

const INTERVAL_VAR: &str = "GARAGE_RUNNER_INTERVAL";
const CONCURRENCY_VAR: &str = "GARAGE_RUNNER_CONCURRENCY";
const DEFAULT_INTERVAL: u64 = 10;
const DEFAULT_CONCURRENCY: usize = 5;

#[derive(Debug, Parser)]
#[command(
    name = "garage",
    about = "Agentic workflow execution engine powered by Claude"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(about = "Start the server to run active tasks through workflow steps")]
    Run(RunArgs),
    #[command(subcommand, about = "Create and list projects")]
    Projects(ProjectCommand),
    #[command(subcommand, about = "Create, update and list tasks")]
    Tasks(TaskCommand),
}

#[derive(Debug, clap::Args)]
struct RunArgs {
    #[arg(
        long,
        default_value = "garage_workflow.toml",
        help = "Path to the workflow TOML file"
    )]
    workflow: PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let message = format!("{err:#}");
            eprintln!("error: {}", message.trim_end());
            ExitCode::FAILURE
        }
    }
}

async fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Run(args) => run_server(args).await,
        command => run_storage(command).await,
    }
}

async fn run_server(args: RunArgs) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_level(false)
        .init();
    let interval = parse_env_u64(INTERVAL_VAR, DEFAULT_INTERVAL)?;
    let concurrency = parse_env_usize(CONCURRENCY_VAR, DEFAULT_CONCURRENCY)?;
    let storage_config = read_storage_config()?;
    let config = RunnerConfig {
        workflow: args.workflow,
        interval: Duration::from_secs(interval),
        concurrency: NonZeroUsize::new(concurrency).ok_or_else(|| {
            anyhow::anyhow!("{CONCURRENCY_VAR} must be a positive integer, got '0'")
        })?,
    };
    let events = stop::StopRequests::listen()?;
    garage_runner::run(config, storage_config, events).await
}

async fn run_storage(command: Command) -> anyhow::Result<()> {
    let config = read_storage_config()?;
    let storage = Storage::connect(&config).await?;
    let result = execute(&storage, command).await;
    storage.close().await;
    result
}

async fn execute(storage: &Storage, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Projects(ProjectCommand::Get { id }) => {
            let projects = storage.get_projects(ProjectFilter { id }).await?;
            print_json(&projects.iter().map(ProjectJson::from).collect::<Vec<_>>())
        }
        Command::Projects(ProjectCommand::Add { name, directory }) => {
            let project = storage
                .create_project(NewProject { name, directory })
                .await?;
            print_json(&ProjectJson::from(&project))
        }
        Command::Tasks(TaskCommand::Get(args)) => {
            let filter: garage_common::TaskFilter = args.into();
            let tasks = storage.get_tasks(filter).await?;
            print_json(&tasks.iter().map(TaskJson::from).collect::<Vec<_>>())
        }
        Command::Tasks(TaskCommand::Add(args)) => {
            let new_task: garage_common::NewTask = args.into();
            let task = storage.create_task(new_task).await?;
            print_json(&TaskJson::from(&task))
        }
        Command::Tasks(TaskCommand::Update(args)) => {
            let update: garage_common::TaskUpdate = args.into();
            let task = storage.update_task(update).await?;
            print_json(&TaskJson::from(&task))
        }
        Command::Tasks(TaskCommand::AddProperty(args)) => {
            let property: garage_common::TaskProperty = args.into();
            let task = storage.set_task_property(property).await?;
            print_json(&TaskJson::from(&task))
        }
        Command::Run(_) => unreachable!(),
    }
}

fn read_storage_config() -> anyhow::Result<StorageConfig> {
    let mut config = StorageConfig::default();
    match env::var(StorageConfig::URL_VAR) {
        Ok(url) => config.url = url,
        Err(VarError::NotPresent) => {}
        Err(VarError::NotUnicode(_)) => {
            anyhow::bail!("{} is not valid Unicode", StorageConfig::URL_VAR);
        }
    }
    match env::var(StorageConfig::MAX_CONNECTIONS_VAR) {
        Ok(val) => {
            config.max_connections = val.parse::<NonZeroU32>().map_err(|_| {
                anyhow::anyhow!(
                    "{} must be a positive integer, got '{val}'",
                    StorageConfig::MAX_CONNECTIONS_VAR
                )
            })?;
        }
        Err(VarError::NotPresent) => {}
        Err(VarError::NotUnicode(_)) => {
            anyhow::bail!(
                "{} is not valid Unicode",
                StorageConfig::MAX_CONNECTIONS_VAR
            );
        }
    }
    Ok(config)
}

fn parse_env_u64(name: &str, default: u64) -> anyhow::Result<u64> {
    match env::var(name) {
        Ok(val) => {
            let value: u64 = val
                .parse()
                .map_err(|_| anyhow::anyhow!("{name} must be a positive integer, got '{val}'"))?;
            if value == 0 {
                anyhow::bail!("{name} must be a positive integer, got '0'");
            }
            Ok(value)
        }
        Err(VarError::NotPresent) => Ok(default),
        Err(VarError::NotUnicode(_)) => anyhow::bail!("{name} is not valid Unicode"),
    }
}

fn parse_env_usize(name: &str, default: usize) -> anyhow::Result<usize> {
    match env::var(name) {
        Ok(val) => {
            let value: usize = val
                .parse()
                .map_err(|_| anyhow::anyhow!("{name} must be a positive integer, got '{val}'"))?;
            if value == 0 {
                anyhow::bail!("{name} must be a positive integer, got '0'");
            }
            Ok(value)
        }
        Err(VarError::NotPresent) => Ok(default),
        Err(VarError::NotUnicode(_)) => anyhow::bail!("{name} is not valid Unicode"),
    }
}
