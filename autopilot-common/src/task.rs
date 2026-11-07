use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    #[default]
    Draft,
    Active,
    Finished,
    Cancelled,
}

impl TaskStatus {
    pub const ALL: [TaskStatus; 4] = [
        TaskStatus::Draft,
        TaskStatus::Active,
        TaskStatus::Finished,
        TaskStatus::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Draft => "DRAFT",
            TaskStatus::Active => "ACTIVE",
            TaskStatus::Finished => "FINISHED",
            TaskStatus::Cancelled => "CANCELLED",
        }
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskStatus {
    type Err = ParseTaskStatusError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        TaskStatus::ALL
            .into_iter()
            .find(|status| status.as_str() == s)
            .ok_or_else(|| ParseTaskStatusError(s.to_owned()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseTaskStatusError(pub String);

impl fmt::Display for ParseTaskStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let allowed: Vec<&str> = TaskStatus::ALL.iter().map(|s| s.as_str()).collect();
        write!(
            f,
            "invalid task status '{}': expected one of {}",
            self.0,
            allowed.join(", ")
        )
    }
}

impl std::error::Error for ParseTaskStatusError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub project_id: i64,
    pub name: Option<String>,
    pub status: TaskStatus,
    pub target_step: Option<String>,
    pub passed_steps: Vec<String>,
    pub metadata: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewTask {
    pub project_id: i64,
    pub name: Option<String>,
    pub target_step: Option<String>,
    pub status: Option<TaskStatus>,
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskUpdate {
    pub id: i64,
    pub project_id: Option<i64>,
    pub name: Option<String>,
    pub target_step: Option<String>,
    pub passed_steps: Option<Vec<String>>,
    pub status: Option<TaskStatus>,
    pub metadata: Option<Value>,
}

impl TaskUpdate {
    pub fn is_empty(&self) -> bool {
        self.project_id.is_none()
            && self.name.is_none()
            && self.target_step.is_none()
            && self.passed_steps.is_none()
            && self.status.is_none()
            && self.metadata.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskProperty {
    pub task_id: i64,
    pub key: String,
    pub value: Value,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskFilter {
    pub project_id: Option<i64>,
    pub id: Option<i64>,
    pub status: Option<TaskStatus>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_through_strings() {
        for status in TaskStatus::ALL {
            assert_eq!(status.as_str().parse::<TaskStatus>(), Ok(status));
            assert_eq!(status.to_string(), status.as_str());
        }
    }

    #[test]
    fn unknown_status_lists_allowed_values() {
        let err = "DONE".parse::<TaskStatus>().unwrap_err();
        assert_eq!(err, ParseTaskStatusError("DONE".to_owned()));
        assert!(
            err.to_string()
                .contains("DRAFT, ACTIVE, FINISHED, CANCELLED")
        );
    }

    #[test]
    fn status_parsing_is_case_sensitive() {
        assert!("draft".parse::<TaskStatus>().is_err());
    }

    #[test]
    fn default_status_is_draft() {
        assert_eq!(TaskStatus::default(), TaskStatus::Draft);
    }

    #[test]
    fn update_with_only_id_is_empty() {
        let update = TaskUpdate {
            id: 1,
            ..Default::default()
        };
        assert!(update.is_empty());
        assert!(
            !TaskUpdate {
                target_step: Some("s2".to_owned()),
                ..update.clone()
            }
            .is_empty()
        );
        assert!(
            !TaskUpdate {
                passed_steps: Some(Vec::new()),
                ..update
            }
            .is_empty()
        );
    }
}
