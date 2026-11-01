use std::io::{self, Write};

use autopilot_common::{Project, Task};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Serialize)]
pub struct ProjectJson<'a> {
    id: i64,
    name: Option<&'a str>,
    directory: Option<&'a str>,
    created_at: i64,
}

impl<'a> From<&'a Project> for ProjectJson<'a> {
    fn from(project: &'a Project) -> Self {
        ProjectJson {
            id: project.id,
            name: project.name.as_deref(),
            directory: project.directory.as_deref(),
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
    metadata: Option<&'a Value>,
    created_at: i64,
    updated_at: i64,
}

impl<'a> From<&'a Task> for TaskJson<'a> {
    fn from(task: &'a Task) -> Self {
        TaskJson {
            id: task.id,
            project_id: task.project_id,
            name: task.name.as_deref(),
            status: task.status.as_str(),
            target_step: task.target_step.as_deref(),
            passed_steps: &task.passed_steps,
            metadata: task.metadata.as_ref(),
            created_at: task.created_at.timestamp(),
            updated_at: task.updated_at.timestamp(),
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
    use autopilot_common::TaskStatus;
    use chrono::DateTime;
    use serde_json::json;

    use super::*;

    #[test]
    fn project_keys_are_ordered_and_unset_fields_are_null() {
        let project = Project {
            id: 1,
            name: None,
            directory: None,
            created_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        };

        assert_eq!(
            serde_json::to_string(&ProjectJson::from(&project)).unwrap(),
            r#"{"id":1,"name":null,"directory":null,"created_at":1700000000}"#
        );
    }

    #[test]
    fn project_directory_is_a_string() {
        let project = Project {
            id: 2,
            name: Some("Backend".to_owned()),
            directory: Some("/work/backend".to_owned()),
            created_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        };

        assert_eq!(
            serde_json::to_string(&ProjectJson::from(&project)).unwrap(),
            r#"{"id":2,"name":"Backend","directory":"/work/backend","created_at":1700000000}"#
        );
    }

    #[test]
    fn task_keys_are_ordered_and_metadata_is_embedded() {
        let task = Task {
            id: 3,
            project_id: 2,
            name: Some("Code review".to_owned()),
            status: TaskStatus::Active,
            target_step: Some("write_code".to_owned()),
            passed_steps: vec!["create_worktree".to_owned(), "checkout_branch".to_owned()],
            metadata: Some(json!({"git_branch": "feature-1"})),
            created_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            updated_at: DateTime::from_timestamp(1_700_000_060, 0).unwrap(),
        };

        assert_eq!(
            serde_json::to_string(&TaskJson::from(&task)).unwrap(),
            concat!(
                r#"{"id":3,"project_id":2,"name":"Code review","status":"ACTIVE","target_step":"write_code","#,
                r#""passed_steps":["create_worktree","checkout_branch"],"#,
                r#""metadata":{"git_branch":"feature-1"},"created_at":1700000000,"updated_at":1700000060}"#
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
            metadata: None,
            created_at: DateTime::from_timestamp(0, 0).unwrap(),
            updated_at: DateTime::from_timestamp(0, 0).unwrap(),
        };

        assert_eq!(
            serde_json::to_string(&TaskJson::from(&task)).unwrap(),
            concat!(
                r#"{"id":1,"project_id":1,"name":null,"status":"DRAFT","target_step":null,"passed_steps":[],"#,
                r#""metadata":null,"created_at":0,"updated_at":0}"#
            )
        );
    }
}
