use std::fs;
use std::io;
use std::str::FromStr;

use autopilot_common::{NewTask, TaskFilter, TaskProperty, TaskStatus, TaskUpdate};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{Args, Parser, Subcommand};
use serde_json::Value;

#[derive(Debug, Parser)]
#[command(
    name = "autopilot-storage",
    about = "A small task tracker backed by SQLite"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(subcommand, about = "Create and list projects")]
    Projects(ProjectCommand),
    #[command(subcommand, about = "Create, update and list tasks")]
    Tasks(TaskCommand),
}

#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    #[command(about = "List all projects, or a single project by its ID")]
    Get {
        #[arg(long, help = "Get only the project with this ID")]
        id: Option<i64>,
    },
    #[command(about = "Create a project")]
    Add {
        #[arg(long, help = "Name of the project")]
        name: Option<String>,
        #[arg(long, value_parser = canonical_directory, help = "Directory of the project, must exist")]
        directory: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum TaskCommand {
    #[command(about = "List tasks, optionally filtered by project and ID")]
    Get(GetTasksArgs),
    #[command(about = "Create a task in a project")]
    Add(AddTaskArgs),
    #[command(about = "Update the given fields of a task")]
    Update(UpdateTaskArgs),
    #[command(about = "Set one top-level property of the task metadata, keeping the others")]
    AddProperty(AddTaskPropertyArgs),
}

#[derive(Debug, Args)]
pub struct GetTasksArgs {
    #[arg(long = "project_id", help = "Get only tasks of this project")]
    pub project_id: Option<i64>,
    #[arg(long, help = "Get only the task with this ID")]
    pub id: Option<i64>,
}

#[derive(Debug, Args)]
pub struct AddTaskArgs {
    #[arg(long = "project_id", help = "ID of the project the task belongs to")]
    pub project_id: i64,
    #[arg(long, help = "Name of the task")]
    pub name: Option<String>,
    #[arg(long = "target_step", help = "Target step of the task")]
    pub target_step: Option<String>,
    #[arg(long, value_parser = status_parser(), default_value_t, help = "Current status of the task")]
    pub status: TaskStatus,
    #[arg(long, value_parser = Value::from_str, help = "Task metadata as JSON")]
    pub metadata: Option<Value>,
}

#[derive(Debug, Args)]
pub struct UpdateTaskArgs {
    #[arg(long, help = "ID of the task to update")]
    pub id: i64,
    #[arg(long = "project_id", help = "Move the task to this project")]
    pub project_id: Option<i64>,
    #[arg(long, help = "New name of the task")]
    pub name: Option<String>,
    #[arg(long = "target_step", help = "New target step of the task")]
    pub target_step: Option<String>,
    #[arg(
        long = "passed_steps",
        value_parser = StepNames::from_str,
        help = "New passed steps of the task as a JSON array of step names, replaces the old ones"
    )]
    pub passed_steps: Option<StepNames>,
    #[arg(long, value_parser = status_parser(), help = "New status of the task")]
    pub status: Option<TaskStatus>,
    #[arg(long, value_parser = Value::from_str, help = "New task metadata as JSON, replaces the old one")]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct StepNames(Vec<String>);

impl FromStr for StepNames {
    type Err = serde_json::Error;

    fn from_str(json: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(json).map(StepNames)
    }
}

#[derive(Debug, Args)]
pub struct AddTaskPropertyArgs {
    #[arg(long, help = "ID of the task to update")]
    pub id: i64,
    #[arg(long, help = "Top-level key of the metadata property")]
    pub key: String,
    #[arg(help = "Value of the property, stored as a string")]
    pub value: String,
}

fn status_parser() -> impl TypedValueParser<Value = TaskStatus> {
    PossibleValuesParser::new(TaskStatus::ALL.map(TaskStatus::as_str))
        .try_map(|status| status.parse::<TaskStatus>())
}

fn canonical_directory(path: &str) -> io::Result<String> {
    let path = fs::canonicalize(path)?;
    if !path.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    path.into_os_string()
        .into_string()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "path is not valid Unicode"))
}

impl From<GetTasksArgs> for TaskFilter {
    fn from(args: GetTasksArgs) -> Self {
        TaskFilter {
            project_id: args.project_id,
            id: args.id,
            status: None,
        }
    }
}

impl From<AddTaskArgs> for NewTask {
    fn from(args: AddTaskArgs) -> Self {
        NewTask {
            project_id: args.project_id,
            name: args.name,
            target_step: args.target_step,
            status: Some(args.status),
            metadata: args.metadata,
        }
    }
}

impl From<UpdateTaskArgs> for TaskUpdate {
    fn from(args: UpdateTaskArgs) -> Self {
        TaskUpdate {
            id: args.id,
            project_id: args.project_id,
            name: args.name,
            target_step: args.target_step,
            passed_steps: args.passed_steps.map(|s| s.0),
            status: args.status,
            metadata: args.metadata,
        }
    }
}

impl From<AddTaskPropertyArgs> for TaskProperty {
    fn from(args: AddTaskPropertyArgs) -> Self {
        TaskProperty {
            task_id: args.id,
            key: args.key,
            value: Value::String(args.value),
        }
    }
}
