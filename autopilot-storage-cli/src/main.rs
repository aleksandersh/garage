mod cli;
mod output;

use std::env::{self, VarError};
use std::num::NonZeroU32;
use std::process::ExitCode;

use anyhow::{Context, bail};
use autopilot_common::{NewProject, ProjectFilter, StorageConfig};
use autopilot_storage::Storage;
use clap::Parser;

use crate::cli::{Cli, Command, ProjectCommand, TaskCommand};
use crate::output::{ProjectJson, TaskJson, print_json};

const DB_URL_VAR: &str = "AUTOPILOT_DB_URL";
const DB_MAX_CONNECTIONS_VAR: &str = "AUTOPILOT_DB_MAX_CONNECTIONS";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(command: Command) -> anyhow::Result<()> {
    let config = storage_config_from_env()?;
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
            let tasks = storage.get_tasks(args.into()).await?;
            print_json(&tasks.iter().map(TaskJson::from).collect::<Vec<_>>())
        }
        Command::Tasks(TaskCommand::Add(args)) => {
            let task = storage.create_task(args.into()).await?;
            print_json(&TaskJson::from(&task))
        }
        Command::Tasks(TaskCommand::Update(args)) => {
            let task = storage.update_task(args.into()).await?;
            print_json(&TaskJson::from(&task))
        }
    }
}

fn storage_config_from_env() -> anyhow::Result<StorageConfig> {
    let mut config = StorageConfig::default();
    if let Some(url) = read_var(DB_URL_VAR)? {
        config.url = url;
    }
    if let Some(value) = read_var(DB_MAX_CONNECTIONS_VAR)? {
        config.max_connections = value.parse::<NonZeroU32>().with_context(|| {
            format!("{DB_MAX_CONNECTIONS_VAR} must be a positive integer, got '{value}'")
        })?;
    }
    Ok(config)
}

fn read_var(name: &str) -> anyhow::Result<Option<String>> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => bail!("{name} is not valid Unicode"),
    }
}
