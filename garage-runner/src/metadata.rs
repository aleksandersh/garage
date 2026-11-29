use std::collections::HashMap;
use std::str::FromStr;

use garage_common::{
    Effort, Model, ParseEffortError, ParseModelError, ParseWorktreeNameError, WorktreeName,
};
use garage_workflow::Workflow;
use serde_json::{Map, Value};

const MODEL: &str = "model";
const EFFORT: &str = "effort";
const GIT_WORKTREE: &str = "git_worktree";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskMetadata {
    pub variables: Map<String, Value>,
    pub worktree: Option<WorktreeName>,
    task: Overrides,
    steps: HashMap<String, Overrides>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Overrides {
    model: Option<Model>,
    effort: Option<Effort>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MetadataError {
    #[error("invalid override '{key}': {error}")]
    Model { key: String, error: ParseModelError },
    #[error("invalid override '{key}': {error}")]
    Effort {
        key: String,
        error: ParseEffortError,
    },
    #[error("invalid 'git_worktree': expected a string, got {0}")]
    WorktreeNotString(String),
    #[error("invalid 'git_worktree': {0}")]
    Worktree(ParseWorktreeNameError),
}

impl TaskMetadata {
    pub fn parse(metadata: Option<&Value>, workflow: &Workflow) -> Result<Self, MetadataError> {
        let Some(Value::Object(properties)) = metadata else {
            return Ok(Self::default());
        };
        let mut variables = properties.clone();
        let task = Overrides::take(&mut variables, "")?;
        let mut steps = HashMap::new();
        for step in workflow.steps() {
            if let Some(Value::Object(properties)) = variables.get_mut(step.name()) {
                let overrides = Overrides::take(properties, &format!("{}.", step.name()))?;
                steps.insert(step.name().to_owned(), overrides);
            }
        }
        let worktree = read_worktree(&variables)?;
        Ok(Self {
            variables,
            worktree,
            task,
            steps,
        })
    }

    pub fn model_for(&self, step_name: &str, default: Model) -> Model {
        self.step_overrides(step_name)
            .model
            .or(self.task.model)
            .unwrap_or(default)
    }

    pub fn effort_for(&self, step_name: &str, default: Effort) -> Effort {
        self.step_overrides(step_name)
            .effort
            .or(self.task.effort)
            .unwrap_or(default)
    }

    fn step_overrides(&self, step_name: &str) -> Overrides {
        self.steps.get(step_name).copied().unwrap_or_default()
    }
}

impl Overrides {
    fn take(properties: &mut Map<String, Value>, prefix: &str) -> Result<Self, MetadataError> {
        let model = properties
            .remove(MODEL)
            .map(|value| parse(value, ParseModelError::new))
            .transpose()
            .map_err(|error| MetadataError::Model {
                key: format!("{prefix}{MODEL}"),
                error,
            })?;
        let effort = properties
            .remove(EFFORT)
            .map(|value| parse(value, ParseEffortError::new))
            .transpose()
            .map_err(|error| MetadataError::Effort {
                key: format!("{prefix}{EFFORT}"),
                error,
            })?;
        Ok(Self { model, effort })
    }
}

fn parse<T: FromStr>(value: Value, invalid: fn(String) -> T::Err) -> Result<T, T::Err> {
    match value {
        Value::String(text) => text.parse(),
        other => Err(invalid(other.to_string())),
    }
}

fn read_worktree(variables: &Map<String, Value>) -> Result<Option<WorktreeName>, MetadataError> {
    match variables.get(GIT_WORKTREE) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) => name.parse().map(Some).map_err(MetadataError::Worktree),
        Some(other) => Err(MetadataError::WorktreeNotString(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use garage_common::WorktreeNameRule;
    use serde_json::json;

    use super::*;

    const WORKFLOW_TOML: &str = r#"
[[steps]]
name = "prd"
prompt = "Hi"
model = "claude-opus-4-6"
effort = "xhigh"

[[steps]]
name = "code"
prompt = "Hi"
model = "claude-opus-5-5"
effort = "high"
"#;

    fn workflow() -> Workflow {
        Workflow::from_toml_str(WORKFLOW_TOML).unwrap()
    }

    fn parsed(metadata: &Value) -> TaskMetadata {
        TaskMetadata::parse(Some(metadata), &workflow()).unwrap()
    }

    fn settings(metadata: &TaskMetadata) -> Vec<(Model, Effort)> {
        workflow()
            .steps()
            .iter()
            .map(|step| {
                (
                    metadata.model_for(step.name(), step.model()),
                    metadata.effort_for(step.name(), step.effort()),
                )
            })
            .collect()
    }

    fn error(metadata: &Value) -> MetadataError {
        TaskMetadata::parse(Some(metadata), &workflow()).unwrap_err()
    }

    fn variables(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(variables) => variables,
            other => panic!("expected an object, got {other}"),
        }
    }

    #[test]
    fn steps_keep_workflow_settings_without_overrides() {
        for metadata in [json!({}), json!({"user_name": "Alex", "prd": "draft"})] {
            assert_eq!(
                settings(&parsed(&metadata)),
                [
                    (Model::ClaudeOpus4_6, Effort::Xhigh),
                    (Model::ClaudeOpus5_5, Effort::High),
                ]
            );
        }
    }

    #[test]
    fn task_wide_overrides_apply_to_every_step() {
        let metadata = parsed(&json!({"model": "claude-fable-5-1", "effort": "medium"}));

        assert_eq!(
            settings(&metadata),
            [
                (Model::ClaudeFable5_1, Effort::Medium),
                (Model::ClaudeFable5_1, Effort::Medium),
            ]
        );
    }

    #[test]
    fn model_and_effort_are_overridden_independently() {
        assert_eq!(
            settings(&parsed(&json!({"model": "claude-fable-5-1"}))),
            [
                (Model::ClaudeFable5_1, Effort::Xhigh),
                (Model::ClaudeFable5_1, Effort::High),
            ]
        );
        assert_eq!(
            settings(&parsed(&json!({"effort": "medium"}))),
            [
                (Model::ClaudeOpus4_6, Effort::Medium),
                (Model::ClaudeOpus5_5, Effort::Medium),
            ]
        );
    }

    #[test]
    fn step_overrides_apply_only_to_their_step() {
        let metadata = parsed(&json!({"prd": {"model": "claude-fable-5-1", "effort": "low"}}));

        assert_eq!(
            settings(&metadata),
            [
                (Model::ClaudeFable5_1, Effort::Low),
                (Model::ClaudeOpus5_5, Effort::High),
            ]
        );
    }

    #[test]
    fn step_overrides_take_priority_over_task_wide_overrides() {
        let metadata = parsed(&json!({
            "model": "claude-sonnet-5-5",
            "effort": "max",
            "prd": {"model": "claude-fable-5-1"},
            "code": {"effort": "low"},
        }));

        assert_eq!(
            settings(&metadata),
            [
                (Model::ClaudeFable5_1, Effort::Max),
                (Model::ClaudeSonnet5_5, Effort::Low),
            ]
        );
    }

    #[test]
    fn step_names_match_exactly() {
        let metadata = parsed(&json!({
            "PRD": {"model": "claude-fable-5-1"},
            "prd.model": "claude-haiku-5-5",
            "prd ": {"effort": "low"},
        }));

        assert_eq!(
            settings(&metadata)[0],
            (Model::ClaudeOpus4_6, Effort::Xhigh)
        );
    }

    #[test]
    fn override_keys_are_not_variables() {
        let metadata = parsed(&json!({
            "model": "claude-fable-5-1",
            "effort": "low",
            "name": "Alice",
            "prd": {"model": "claude-haiku-5-5", "effort": "max", "notes": "short"},
            "code": {"model": "claude-haiku-5-5"},
            "review": {"model": "anything"},
        }));

        assert_eq!(
            metadata.variables,
            variables(json!({
                "name": "Alice",
                "prd": {"notes": "short"},
                "code": {},
                "review": {"model": "anything"},
            }))
        );
    }

    #[test]
    fn metadata_other_than_an_object_has_no_variables_or_overrides() {
        for metadata in [
            None,
            Some(Value::Null),
            Some(json!([1, 2])),
            Some(json!("model")),
        ] {
            assert_eq!(
                TaskMetadata::parse(metadata.as_ref(), &workflow()),
                Ok(TaskMetadata::default()),
                "{metadata:?}"
            );
        }
    }

    #[test]
    fn invalid_task_wide_overrides_fail() {
        assert_eq!(
            error(&json!({"model": "gpt-4"})),
            MetadataError::Model {
                key: "model".to_owned(),
                error: ParseModelError::new("gpt-4".to_owned()),
            }
        );
        assert_eq!(
            error(&json!({"effort": "extreme"})),
            MetadataError::Effort {
                key: "effort".to_owned(),
                error: ParseEffortError::new("extreme".to_owned()),
            }
        );
    }

    #[test]
    fn invalid_step_overrides_fail_for_every_step() {
        assert_eq!(
            error(&json!({"code": {"model": "CLAUDE-OPUS-4-6"}})),
            MetadataError::Model {
                key: "code.model".to_owned(),
                error: ParseModelError::new("CLAUDE-OPUS-4-6".to_owned()),
            }
        );
        assert_eq!(
            error(&json!({"prd": {"effort": "HIGH"}})),
            MetadataError::Effort {
                key: "prd.effort".to_owned(),
                error: ParseEffortError::new("HIGH".to_owned()),
            }
        );
    }

    #[test]
    fn invalid_task_wide_override_fails_even_when_step_overrides_it() {
        let err = error(&json!({"model": "gpt-4", "prd": {"model": "claude-fable-5-1"}}));

        assert_eq!(
            err,
            MetadataError::Model {
                key: "model".to_owned(),
                error: ParseModelError::new("gpt-4".to_owned()),
            }
        );
    }

    #[test]
    fn non_string_overrides_fail_with_their_json() {
        let cases = [
            (json!({"model": 5}), "5"),
            (json!({"model": null}), "null"),
            (
                json!({"prd": {"model": ["claude-fable-5-1"]}}),
                "[\"claude-fable-5-1\"]",
            ),
        ];

        for (metadata, shown) in cases {
            let err = error(&metadata);

            assert!(
                matches!(&err, MetadataError::Model { error, .. } if error.value == shown),
                "{err:?}"
            );
        }
        assert!(matches!(
            error(&json!({"effort": {"prd": "low"}})),
            MetadataError::Effort { error, .. } if error.value == "{\"prd\":\"low\"}"
        ));
    }

    #[test]
    fn error_names_the_override_key_and_allowed_values() {
        assert_eq!(
            error(&json!({"prd": {"effort": "extreme"}})).to_string(),
            "invalid override 'prd.effort': invalid effort 'extreme': expected one of low, medium, high, xhigh, max"
        );
    }

    #[test]
    fn git_worktree_is_read_and_stays_a_variable() {
        let metadata = parsed(&json!({"git_worktree": "feat-x", "branch": "main"}));

        assert_eq!(metadata.worktree, Some("feat-x".parse().unwrap()));
        assert_eq!(
            metadata.variables,
            variables(json!({"git_worktree": "feat-x", "branch": "main"}))
        );
    }

    #[test]
    fn absent_or_null_git_worktree_gives_no_worktree() {
        for metadata in [json!({"name": "fix bug"}), json!({"git_worktree": null})] {
            assert_eq!(parsed(&metadata).worktree, None, "{metadata}");
        }
    }

    #[test]
    fn non_string_git_worktree_fails_with_its_json() {
        let cases = [
            (json!(42), "42"),
            (json!({"name": "feat-x"}), "{\"name\":\"feat-x\"}"),
            (json!(["feat-x"]), "[\"feat-x\"]"),
            (json!(true), "true"),
        ];

        for (worktree, shown) in cases {
            assert_eq!(
                error(&json!({ "git_worktree": worktree })),
                MetadataError::WorktreeNotString(shown.to_owned())
            );
        }
    }

    #[test]
    fn invalid_git_worktree_name_fails_naming_the_broken_rule() {
        for (name, rule) in [
            ("", WorktreeNameRule::NonEmpty),
            ("-x", WorktreeNameRule::NoLeadingDash),
            ("../escape", WorktreeNameRule::NoDotSegments),
            ("feat x", WorktreeNameRule::SegmentCharacters),
        ] {
            assert_eq!(
                error(&json!({ "git_worktree": name })),
                MetadataError::Worktree(ParseWorktreeNameError {
                    name: name.to_owned(),
                    rule,
                })
            );
        }
    }

    #[test]
    fn worktree_errors_name_the_key_and_the_problem() {
        assert_eq!(
            error(&json!({"git_worktree": 42})).to_string(),
            "invalid 'git_worktree': expected a string, got 42"
        );
        assert_eq!(
            error(&json!({"git_worktree": "-x"})).to_string(),
            "invalid 'git_worktree': invalid worktree name '-x': must not start with '-'"
        );
    }
}
