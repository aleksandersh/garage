use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::named_enum::{self, NamedEnum, ParseNamedEnumError};
use crate::property_key::PropertyKey;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    #[default]
    Draft,
    Active,
    Finished,
    Cancelled,
}

impl NamedEnum for TaskStatus {
    const ALL: &[Self] = &[Self::Draft, Self::Active, Self::Finished, Self::Cancelled];
    const KIND: &str = "task status";

    fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "DRAFT",
            Self::Active => "ACTIVE",
            Self::Finished => "FINISHED",
            Self::Cancelled => "CANCELLED",
        }
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskStatus {
    type Err = ParseNamedEnumError<Self>;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        named_enum::parse_named_enum(s)
    }
}

pub type ParseTaskStatusError = ParseNamedEnumError<TaskStatus>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub project_id: i64,
    pub name: Option<String>,
    pub status: TaskStatus,
    pub target_step: Option<String>,
    pub passed_steps: Vec<String>,
    pub properties: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub next_process_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewTask {
    pub project_id: i64,
    pub name: Option<String>,
    pub target_step: Option<String>,
    pub status: Option<TaskStatus>,
    pub properties: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskUpdate {
    pub id: i64,
    pub project_id: Option<i64>,
    pub name: Option<String>,
    pub target_step: Option<String>,
    pub passed_steps: Option<Vec<String>>,
    pub status: Option<TaskStatus>,
    pub properties: Option<Value>,
}

impl TaskUpdate {
    pub fn is_empty(&self) -> bool {
        self.project_id.is_none()
            && self.name.is_none()
            && self.target_step.is_none()
            && self.passed_steps.is_none()
            && self.status.is_none()
            && self.properties.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskProperty {
    pub task_id: i64,
    pub key: PropertyKey,
    pub value: Value,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskFilter {
    pub project_id: Option<i64>,
    pub id: Option<i64>,
    pub status: Option<TaskStatus>,
    pub ready_at: Option<DateTime<Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_through_strings() {
        for &status in TaskStatus::ALL {
            assert_eq!(status.as_str().parse::<TaskStatus>(), Ok(status));
            assert_eq!(status.to_string(), status.as_str());
        }
    }

    #[test]
    fn unknown_status_lists_allowed_values() {
        let err = "DONE".parse::<TaskStatus>().unwrap_err();
        assert_eq!(err, ParseTaskStatusError::new("DONE".to_owned()));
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
