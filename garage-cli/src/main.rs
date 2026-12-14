mod commands;
mod keyboard;
mod output;
mod stop;

use std::env::{self, VarError};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use clap::{Parser, Subcommand};
use garage_common::{NewProject, ProjectFilter, StorageConfig};
use garage_runner::{LogConfig, RunnerConfig};
use garage_storage::Storage;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::commands::{ProjectCommand, TaskCommand};
use crate::output::{ProjectJson, TaskJson};

const INTERVAL_VAR: &str = "GARAGE_RUNNER_INTERVAL";
const CONCURRENCY_VAR: &str = "GARAGE_RUNNER_CONCURRENCY";
const LOG_DIR_VAR: &str = "GARAGE_LOG_DIR";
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

enum StorageCommand {
    Projects(ProjectCommand),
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
        Command::Projects(cmd) => run_storage(StorageCommand::Projects(cmd)).await,
        Command::Tasks(cmd) => run_storage(StorageCommand::Tasks(cmd)).await,
    }
}

async fn run_server(args: RunArgs) -> anyhow::Result<()> {
    let log_config = read_log_config();
    tracing_subscriber::registry()
        .with(LevelFilter::INFO)
        .with(garage_runner::terminal_layer())
        .with(garage_runner::task_log_layer(&log_config))
        .init();
    let interval = parse_env::<NonZeroU64>(
        INTERVAL_VAR,
        NonZeroU64::new(DEFAULT_INTERVAL).expect("default is non-zero"),
    )?;
    let concurrency = parse_env::<NonZeroUsize>(
        CONCURRENCY_VAR,
        NonZeroUsize::new(DEFAULT_CONCURRENCY).expect("default is non-zero"),
    )?;
    let storage_config = read_storage_config()?;
    let config = RunnerConfig {
        workflow: args.workflow,
        interval: Duration::from_secs(interval.get()),
        concurrency,
    };
    let events = stop::ControlEvents::listen()?;
    Ok(garage_runner::run(config, storage_config, events).await?)
}

async fn run_storage(command: StorageCommand) -> anyhow::Result<()> {
    let config = read_storage_config()?;
    let storage = Storage::connect(&config).await?;
    let result = execute(&storage, command).await;
    storage.close().await;
    result
}

async fn execute(storage: &Storage, command: StorageCommand) -> anyhow::Result<()> {
    match command {
        StorageCommand::Projects(ProjectCommand::Get { id }) => {
            let projects = storage.get_projects(ProjectFilter { id }).await?;
            output::print_json(&projects.iter().map(ProjectJson::from).collect::<Vec<_>>())
        }
        StorageCommand::Projects(ProjectCommand::Add { name, directory }) => {
            let project = storage
                .create_project(NewProject { name, directory })
                .await?;
            output::print_json(&ProjectJson::from(&project))
        }
        StorageCommand::Tasks(TaskCommand::Get(args)) => {
            let filter: garage_common::TaskFilter = args.into();
            let tasks = storage.get_tasks(filter).await?;
            output::print_json(&tasks.iter().map(TaskJson::from).collect::<Vec<_>>())
        }
        StorageCommand::Tasks(TaskCommand::Add(args)) => {
            let new_task: garage_common::NewTask = args.into();
            let task = storage.create_task(new_task).await?;
            output::print_json(&TaskJson::from(&task))
        }
        StorageCommand::Tasks(TaskCommand::Update(args)) => {
            let update: garage_common::TaskUpdate = args.into();
            let task = storage.update_task(update).await?;
            output::print_json(&TaskJson::from(&task))
        }
        StorageCommand::Tasks(TaskCommand::SetProperty(args)) => {
            let property: garage_common::TaskProperty = args.into();
            let task = storage.set_task_property(property).await?;
            output::print_json(&TaskJson::from(&task))
        }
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
        Ok(value) => {
            config.max_connections = value.parse::<NonZeroU32>().map_err(|_| {
                anyhow::anyhow!(
                    "{} must be a positive integer, got '{value}'",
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

fn read_log_config() -> LogConfig {
    LogConfig {
        dir: env::var_os(LOG_DIR_VAR)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from),
    }
}

fn parse_env<T: FromStr>(name: &str, default: T) -> anyhow::Result<T> {
    match env::var(name) {
        Ok(value) => value
            .parse()
            .map_err(|_| anyhow::anyhow!("{name} must be a positive integer, got '{value}'")),
        Err(VarError::NotPresent) => Ok(default),
        Err(VarError::NotUnicode(_)) => anyhow::bail!("{name} is not valid Unicode"),
    }
}
