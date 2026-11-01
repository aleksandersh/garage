use std::collections::HashMap;
use std::str::FromStr;

use autopilot_common::{Effort, Model, ParseEffortError, ParseModelError};
use autopilot_workflow::{Step, Workflow};
use serde_json::{Map, Value};

const MODEL: &str = "model";
const EFFORT: &str = "effort";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskMetadata {
    pub variables: Map<String, Value>,
    task: Overrides,
    steps: HashMap<String, Overrides>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Overrides {
    model: Option<Model>,
    effort: Option<Effort>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OverrideError {
    #[error("invalid override '{key}': {error}")]
    Model { key: String, error: ParseModelError },
    #[error("invalid override '{key}': {error}")]
    Effort {
        key: String,
        error: ParseEffortError,
    },
}

impl TaskMetadata {
    pub fn parse(metadata: Option<&Value>, workflow: &Workflow) -> Result<Self, OverrideError> {
        let Some(Value::Object(properties)) = metadata else {
            return Ok(TaskMetadata::default());
        };
        let mut variables = properties.clone();
        let task = Overrides::take(&mut variables, "")?;
        let mut steps = HashMap::new();
        for step in &workflow.steps {
            if let Some(Value::Object(properties)) = variables.get_mut(&step.name) {
                let overrides = Overrides::take(properties, &format!("{}.", step.name))?;
                steps.insert(step.name.clone(), overrides);
            }
        }
        Ok(TaskMetadata {
            variables,
            task,
            steps,
        })
    }

    pub fn model(&self, step: &Step) -> Model {
        self.step_overrides(step)
            .model
            .or(self.task.model)
            .unwrap_or(step.model)
    }

    pub fn effort(&self, step: &Step) -> Effort {
        self.step_overrides(step)
            .effort
            .or(self.task.effort)
            .unwrap_or(step.effort)
    }

    fn step_overrides(&self, step: &Step) -> Overrides {
        self.steps.get(&step.name).copied().unwrap_or_default()
    }
}

impl Overrides {
    fn take(properties: &mut Map<String, Value>, prefix: &str) -> Result<Self, OverrideError> {
        let model = properties
            .remove(MODEL)
            .map(|value| parse(value, ParseModelError))
            .transpose()
            .map_err(|error| OverrideError::Model {
                key: format!("{prefix}{MODEL}"),
                error,
            })?;
        let effort = properties
            .remove(EFFORT)
            .map(|value| parse(value, ParseEffortError))
            .transpose()
            .map_err(|error| OverrideError::Effort {
                key: format!("{prefix}{EFFORT}"),
                error,
            })?;
        Ok(Overrides { model, effort })
    }
}

fn parse<T: FromStr>(value: Value, invalid: fn(String) -> T::Err) -> Result<T, T::Err> {
    match value {
        Value::String(text) => text.parse(),
        other => Err(invalid(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn workflow() -> Workflow {
        Workflow {
            steps: vec![
                step("prd", Model::ClaudeOpus4_6, Effort::Xhigh),
                step("code", Model::ClaudeOpus5_5, Effort::High),
            ],
        }
    }

    fn step(name: &str, model: Model, effort: Effort) -> Step {
        Step {
            name: name.to_owned(),
            prompt: "Hi".to_owned(),
            model,
            effort,
            on_complete: None,
            dependencies: Vec::new(),
        }
    }

    fn parsed(metadata: Value) -> TaskMetadata {
        TaskMetadata::parse(Some(&metadata), &workflow()).unwrap()
    }

    fn settings(metadata: &TaskMetadata) -> Vec<(Model, Effort)> {
        workflow()
            .steps
            .iter()
            .map(|step| (metadata.model(step), metadata.effort(step)))
            .collect()
    }

    fn error(metadata: Value) -> OverrideError {
        TaskMetadata::parse(Some(&metadata), &workflow()).unwrap_err()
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
                settings(&parsed(metadata)),
                [
                    (Model::ClaudeOpus4_6, Effort::Xhigh),
                    (Model::ClaudeOpus5_5, Effort::High),
                ]
            );
        }
    }

    #[test]
    fn task_wide_overrides_apply_to_every_step() {
        let metadata = parsed(json!({"model": "claude-fable-5-1", "effort": "medium"}));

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
            settings(&parsed(json!({"model": "claude-fable-5-1"}))),
            [
                (Model::ClaudeFable5_1, Effort::Xhigh),
                (Model::ClaudeFable5_1, Effort::High),
            ]
        );
        assert_eq!(
            settings(&parsed(json!({"effort": "medium"}))),
            [
                (Model::ClaudeOpus4_6, Effort::Medium),
                (Model::ClaudeOpus5_5, Effort::Medium),
            ]
        );
    }

    #[test]
    fn step_overrides_apply_only_to_their_step() {
        let metadata = parsed(json!({"prd": {"model": "claude-fable-5-1", "effort": "low"}}));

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
        let metadata = parsed(json!({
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
        let metadata = parsed(json!({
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
        let metadata = parsed(json!({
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
            error(json!({"model": "gpt-4"})),
            OverrideError::Model {
                key: "model".to_owned(),
                error: ParseModelError("gpt-4".to_owned()),
            }
        );
        assert_eq!(
            error(json!({"effort": "extreme"})),
            OverrideError::Effort {
                key: "effort".to_owned(),
                error: ParseEffortError("extreme".to_owned()),
            }
        );
    }

    #[test]
    fn invalid_step_overrides_fail_for_every_step() {
        assert_eq!(
            error(json!({"code": {"model": "CLAUDE-OPUS-4-6"}})),
            OverrideError::Model {
                key: "code.model".to_owned(),
                error: ParseModelError("CLAUDE-OPUS-4-6".to_owned()),
            }
        );
        assert_eq!(
            error(json!({"prd": {"effort": "HIGH"}})),
            OverrideError::Effort {
                key: "prd.effort".to_owned(),
                error: ParseEffortError("HIGH".to_owned()),
            }
        );
    }

    #[test]
    fn invalid_task_wide_override_fails_even_when_step_overrides_it() {
        let err = error(json!({"model": "gpt-4", "prd": {"model": "claude-fable-5-1"}}));

        assert_eq!(
            err,
            OverrideError::Model {
                key: "model".to_owned(),
                error: ParseModelError("gpt-4".to_owned()),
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
            let err = error(metadata);

            assert!(
                matches!(&err, OverrideError::Model { error, .. } if error.0 == shown),
                "{err:?}"
            );
        }
        assert!(matches!(
            error(json!({"effort": {"prd": "low"}})),
            OverrideError::Effort { error, .. } if error.0 == "{\"prd\":\"low\"}"
        ));
    }

    #[test]
    fn error_names_the_override_key_and_allowed_values() {
        assert_eq!(
            error(json!({"prd": {"effort": "extreme"}})).to_string(),
            "invalid override 'prd.effort': invalid effort 'extreme': expected one of low, medium, high, xhigh, max"
        );
    }
}
