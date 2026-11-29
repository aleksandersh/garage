use std::io::{self, Write};

use garage_common::{NamedEnum, Project, Task};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Serialize)]
pub struct ProjectJson<'a> {
    id: i64,
    name: Option<&'a str>,
    directory: &'a str,
    created_at: i64,
}

impl<'a> From<&'a Project> for ProjectJson<'a> {
    fn from(project: &'a Project) -> Self {
        Self {
            id: project.id,
            name: project.name.as_deref(),
            directory: &project.directory,
            created_at: project.created_at.timestamp(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TaskJson<'a> {
    id: i64,
    project_id: i64,
    name: Option<&'a str>,
    status: &'static str,
    target_step: Option<&'a str>,
    passed_steps: &'a [String],
    properties: Option<&'a Value>,
    created_at: i64,
    updated_at: i64,
    next_process_at: i64,
}

impl<'a> From<&'a Task> for TaskJson<'a> {
    fn from(task: &'a Task) -> Self {
        Self {
            id: task.id,
            project_id: task.project_id,
            name: task.name.as_deref(),
            status: task.status.as_str(),
            target_step: task.target_step.as_deref(),
            passed_steps: &task.passed_steps,
            properties: task.properties.as_ref(),
            created_at: task.created_at.timestamp(),
            updated_at: task.updated_at.timestamp(),
            next_process_at: task.next_process_at.timestamp(),
        }
    }
}

pub fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    writeln!(stdout)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use garage_common::TaskStatus;
    use serde_json::json;

    use super::*;

    #[test]
    fn project_keys_are_ordered_and_unset_fields_are_null() {
        let project = Project {
            id: 1,
            name: None,
            directory: "/work/alpha".to_owned(),
            created_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        };

        assert_eq!(
            serde_json::to_string(&ProjectJson::from(&project)).unwrap(),
            r#"{"id":1,"name":null,"directory":"/work/alpha","created_at":1700000000}"#
        );
    }

    #[test]
    fn project_directory_is_a_string() {
        let project = Project {
            id: 2,
            name: Some("Backend".to_owned()),
            directory: "/work/backend".to_owned(),
            created_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        };

        assert_eq!(
            serde_json::to_string(&ProjectJson::from(&project)).unwrap(),
            r#"{"id":2,"name":"Backend","directory":"/work/backend","created_at":1700000000}"#
        );
    }

    #[test]
    fn task_keys_are_ordered_and_properties_are_embedded() {
        let task = Task {
            id: 3,
            project_id: 2,
            name: Some("Code review".to_owned()),
            status: TaskStatus::Active,
            target_step: Some("write_code".to_owned()),
            passed_steps: vec!["create_worktree".to_owned(), "checkout_branch".to_owned()],
            properties: Some(json!({"git_branch": "feature-1"})),
            created_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            updated_at: DateTime::from_timestamp(1_700_000_060, 0).unwrap(),
            next_process_at: DateTime::from_timestamp(1_700_000_090, 0).unwrap(),
        };

        assert_eq!(
            serde_json::to_string(&TaskJson::from(&task)).unwrap(),
            concat!(
                r#"{"id":3,"project_id":2,"name":"Code review","status":"ACTIVE","target_step":"write_code","#,
                r#""passed_steps":["create_worktree","checkout_branch"],"#,
                r#""properties":{"git_branch":"feature-1"},"created_at":1700000000,"updated_at":1700000060,"#,
                r#""next_process_at":1700000090}"#
            )
        );
    }

    #[test]
    fn unset_task_fields_are_null_and_passed_steps_are_empty() {
        let task = Task {
            id: 1,
            project_id: 1,
            name: None,
            status: TaskStatus::Draft,
            target_step: None,
            passed_steps: Vec::new(),
            properties: None,
            created_at: DateTime::from_timestamp(0, 0).unwrap(),
            updated_at: DateTime::from_timestamp(0, 0).unwrap(),
            next_process_at: DateTime::from_timestamp(0, 0).unwrap(),
        };

        assert_eq!(
            serde_json::to_string(&TaskJson::from(&task)).unwrap(),
            concat!(
                r#"{"id":1,"project_id":1,"name":null,"status":"DRAFT","target_step":null,"passed_steps":[],"#,
                r#""properties":null,"created_at":0,"updated_at":0,"next_process_at":0}"#
            )
        );
    }
}
