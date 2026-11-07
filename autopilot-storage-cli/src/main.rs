mod cli;
mod output;

use std::process::ExitCode;

use autopilot_common::{NewProject, ProjectFilter, StorageConfig};
use autopilot_storage::Storage;
use clap::Parser;

use crate::cli::{Cli, Command, ProjectCommand, TaskCommand};
use crate::output::{ProjectJson, TaskJson, print_json};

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
    let config = StorageConfig::from_env()?;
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
            let filter: autopilot_common::TaskFilter = args.into();
            let tasks = storage.get_tasks(filter).await?;
            print_json(&tasks.iter().map(TaskJson::from).collect::<Vec<_>>())
        }
        Command::Tasks(TaskCommand::Add(args)) => {
            let new_task: autopilot_common::NewTask = args.into();
            let task = storage.create_task(new_task).await?;
            print_json(&TaskJson::from(&task))
        }
        Command::Tasks(TaskCommand::Update(args)) => {
            let update: autopilot_common::TaskUpdate = args.into();
            let task = storage.update_task(update).await?;
            print_json(&TaskJson::from(&task))
        }
        Command::Tasks(TaskCommand::AddProperty(args)) => {
            let property: autopilot_common::TaskProperty = args.into();
            let task = storage.set_task_property(property).await?;
            print_json(&TaskJson::from(&task))
        }
    }
}
