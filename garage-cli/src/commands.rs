use std::fs;
use std::io;
use std::str::FromStr;

use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{Args, Subcommand};
use garage_common::{
    NamedEnum, NewTask, PropertyKey, TaskFilter, TaskProperty, TaskStatus, TaskUpdate,
};
use serde_json::Value;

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
        directory: String,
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
    #[command(about = "Set one task property, keeping the others")]
    SetProperty(SetTaskPropertyArgs),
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
    #[arg(long, value_parser = Value::from_str, help = "Task properties as JSON")]
    pub properties: Option<Value>,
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
    #[arg(
        long,
        value_parser = Value::from_str,
        help = "New task properties as JSON, replaces the old ones"
    )]
    pub properties: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct StepNames(Vec<String>);

impl FromStr for StepNames {
    type Err = serde_json::Error;

    fn from_str(json: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(json).map(Self)
    }
}

#[derive(Debug, Args)]
pub struct SetTaskPropertyArgs {
    #[arg(long, help = "ID of the task to update")]
    pub id: i64,
    #[arg(
        long,
        value_parser = PropertyKey::from_str,
        help = "Key of the property, dots separate nested object keys, e.g. specs.proposal_path"
    )]
    pub key: PropertyKey,
    #[arg(help = "Value of the property, stored as a string")]
    pub value: String,
}

fn status_parser() -> impl TypedValueParser<Value = TaskStatus> {
    PossibleValuesParser::new(TaskStatus::ALL.iter().map(|s| s.as_str()))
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
        Self {
            project_id: args.project_id,
            id: args.id,
            status: None,
            ready_at: None,
        }
    }
}

impl From<AddTaskArgs> for NewTask {
    fn from(args: AddTaskArgs) -> Self {
        Self {
            project_id: args.project_id,
            name: args.name,
            target_step: args.target_step,
            status: Some(args.status),
            properties: args.properties,
        }
    }
}

impl From<UpdateTaskArgs> for TaskUpdate {
    fn from(args: UpdateTaskArgs) -> Self {
        Self {
            id: args.id,
            project_id: args.project_id,
            name: args.name,
            target_step: args.target_step,
            passed_steps: args.passed_steps.map(|s| s.0),
            status: args.status,
            properties: args.properties,
        }
    }
}

impl From<SetTaskPropertyArgs> for TaskProperty {
    fn from(args: SetTaskPropertyArgs) -> Self {
        Self {
            task_id: args.id,
            key: args.key,
            value: Value::String(args.value),
        }
    }
}
