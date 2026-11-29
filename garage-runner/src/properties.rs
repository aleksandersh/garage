use std::collections::HashMap;

use garage_common::{
    Effort, Model, ParseEffortError, ParseModelError, ParseWorktreeNameError, RESERVED_PROPERTY,
    WorktreeName,
};
use garage_workflow::Workflow;
use serde_json::{Map, Value};

const MODEL: &str = "model";
const EFFORT: &str = "effort";
const GIT_WORKTREE: &str = "git_worktree";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskProperties {
    pub variables: Map<String, Value>,
    pub worktree: Option<WorktreeName>,
    task: Overrides,
    steps: HashMap<String, Overrides>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Overrides {
    model: Option<Model>,
    effort: Option<Effort>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PropertiesError {
    #[error("invalid override '{key}': {error}")]
    Model { key: String, error: ParseModelError },
    #[error("invalid override '{key}': expected a string, got {value}")]
    ModelNotString { key: String, value: String },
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

impl TaskProperties {
    pub fn parse(properties: Option<&Value>, workflow: &Workflow) -> Result<Self, PropertiesError> {
        let Some(Value::Object(properties)) = properties else {
            return Ok(Self::default());
        };
        let mut variables = properties.clone();
        variables.remove(RESERVED_PROPERTY);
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

    pub fn model_for<'a>(&'a self, step_name: &str, default: &'a Model) -> &'a Model {
        self.step_overrides(step_name)
            .and_then(|overrides| overrides.model.as_ref())
            .or(self.task.model.as_ref())
            .unwrap_or(default)
    }

    pub fn effort_for(&self, step_name: &str, default: Effort) -> Effort {
        self.step_overrides(step_name)
            .and_then(|overrides| overrides.effort)
            .or(self.task.effort)
            .unwrap_or(default)
    }

    fn step_overrides(&self, step_name: &str) -> Option<&Overrides> {
        self.steps.get(step_name)
    }
}

impl Overrides {
    fn take(properties: &mut Map<String, Value>, prefix: &str) -> Result<Self, PropertiesError> {
        let model = properties
            .remove(MODEL)
            .map(|value| parse_model(value, &format!("{prefix}{MODEL}")))
            .transpose()?;
        let effort = properties
            .remove(EFFORT)
            .map(parse_effort)
            .transpose()
            .map_err(|error| PropertiesError::Effort {
                key: format!("{prefix}{EFFORT}"),
                error,
            })?;
        Ok(Self { model, effort })
    }
}

fn parse_model(value: Value, key: &str) -> Result<Model, PropertiesError> {
    match value {
        Value::String(text) => text.parse().map_err(|error| PropertiesError::Model {
            key: key.to_owned(),
            error,
        }),
        other => Err(PropertiesError::ModelNotString {
            key: key.to_owned(),
            value: other.to_string(),
        }),
    }
}

fn parse_effort(value: Value) -> Result<Effort, ParseEffortError> {
    match value {
        Value::String(text) => text.parse(),
        other => Err(ParseEffortError::new(other.to_string())),
    }
}

fn read_worktree(variables: &Map<String, Value>) -> Result<Option<WorktreeName>, PropertiesError> {
    match variables.get(GIT_WORKTREE) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) => name.parse().map(Some).map_err(PropertiesError::Worktree),
        Some(other) => Err(PropertiesError::WorktreeNotString(other.to_string())),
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

    fn parsed(properties: &Value) -> TaskProperties {
        TaskProperties::parse(Some(properties), &workflow()).unwrap()
    }

    fn settings(properties: &TaskProperties) -> Vec<(String, Effort)> {
        workflow()
            .steps()
            .iter()
            .map(|step| {
                (
                    properties.model_for(step.name(), step.model()).to_string(),
                    properties.effort_for(step.name(), step.effort()),
                )
            })
            .collect()
    }

    fn setting(model: &str, effort: Effort) -> (String, Effort) {
        (model.to_owned(), effort)
    }

    fn error(properties: &Value) -> PropertiesError {
        TaskProperties::parse(Some(properties), &workflow()).unwrap_err()
    }

    fn variables(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(variables) => variables,
            other => panic!("expected an object, got {other}"),
        }
    }

    #[test]
    fn steps_keep_workflow_settings_without_overrides() {
        for properties in [json!({}), json!({"user_name": "Alex", "prd": "draft"})] {
            assert_eq!(
                settings(&parsed(&properties)),
                [
                    setting("claude-opus-4-6", Effort::Xhigh),
                    setting("claude-opus-5-5", Effort::High),
                ]
            );
        }
    }

    #[test]
    fn task_wide_overrides_apply_to_every_step() {
        let properties = parsed(&json!({"model": "claude-fable-5-1", "effort": "medium"}));

        assert_eq!(
            settings(&properties),
            [
                setting("claude-fable-5-1", Effort::Medium),
                setting("claude-fable-5-1", Effort::Medium),
            ]
        );
    }

    #[test]
    fn model_and_effort_are_overridden_independently() {
        assert_eq!(
            settings(&parsed(&json!({"model": "claude-fable-5-1"}))),
            [
                setting("claude-fable-5-1", Effort::Xhigh),
                setting("claude-fable-5-1", Effort::High),
            ]
        );
        assert_eq!(
            settings(&parsed(&json!({"effort": "medium"}))),
            [
                setting("claude-opus-4-6", Effort::Medium),
                setting("claude-opus-5-5", Effort::Medium),
            ]
        );
    }

    #[test]
    fn step_overrides_apply_only_to_their_step() {
        let properties = parsed(&json!({"prd": {"model": "claude-fable-5-1", "effort": "low"}}));

        assert_eq!(
            settings(&properties),
            [
                setting("claude-fable-5-1", Effort::Low),
                setting("claude-opus-5-5", Effort::High),
            ]
        );
    }

    #[test]
    fn step_overrides_take_priority_over_task_wide_overrides() {
        let properties = parsed(&json!({
            "model": "claude-sonnet-5-5",
            "effort": "max",
            "prd": {"model": "claude-fable-5-1"},
            "code": {"effort": "low"},
        }));

        assert_eq!(
            settings(&properties),
            [
                setting("claude-fable-5-1", Effort::Max),
                setting("claude-sonnet-5-5", Effort::Low),
            ]
        );
    }

    #[test]
    fn step_names_match_exactly() {
        let properties = parsed(&json!({
            "PRD": {"model": "claude-fable-5-1"},
            "prd.model": "claude-haiku-5-5",
            "prd ": {"effort": "low"},
        }));

        assert_eq!(
            settings(&properties)[0],
            setting("claude-opus-4-6", Effort::Xhigh)
        );
    }

    #[test]
    fn override_keys_are_not_variables() {
        let properties = parsed(&json!({
            "model": "claude-fable-5-1",
            "effort": "low",
            "name": "Alice",
            "prd": {"model": "claude-haiku-5-5", "effort": "max", "notes": "short"},
            "code": {"model": "claude-haiku-5-5"},
            "review": {"model": "anything"},
        }));

        assert_eq!(
            properties.variables,
            variables(json!({
                "name": "Alice",
                "prd": {"notes": "short"},
                "code": {},
                "review": {"model": "anything"},
            }))
        );
    }

    #[test]
    fn reserved_garage_key_is_not_a_variable() {
        let properties = parsed(&json!({"garage": {"task_id": 99}, "branch": "main"}));

        assert_eq!(properties.variables, variables(json!({"branch": "main"})));
    }

    #[test]
    fn nested_garage_keys_stay_variables() {
        let properties = parsed(&json!({"specs": {"garage": 1}}));

        assert_eq!(
            properties.variables,
            variables(json!({"specs": {"garage": 1}}))
        );
    }

    #[test]
    fn properties_other_than_an_object_have_no_variables_or_overrides() {
        for properties in [
            None,
            Some(Value::Null),
            Some(json!([1, 2])),
            Some(json!("model")),
        ] {
            assert_eq!(
                TaskProperties::parse(properties.as_ref(), &workflow()),
                Ok(TaskProperties::default()),
                "{properties:?}"
            );
        }
    }

    #[test]
    fn any_non_blank_model_override_is_kept_unchanged() {
        for model in ["claude-opus-6-0", "opus", "CLAUDE-OPUS-4-6", " gpt-4 "] {
            assert_eq!(
                settings(&parsed(&json!({ "model": model }))),
                [setting(model, Effort::Xhigh), setting(model, Effort::High)],
                "{model:?}"
            );
        }
    }

    #[test]
    fn step_model_override_uses_any_model_only_for_its_step() {
        assert_eq!(
            settings(&parsed(&json!({"prd": {"model": "my-custom-model"}}))),
            [
                setting("my-custom-model", Effort::Xhigh),
                setting("claude-opus-5-5", Effort::High),
            ]
        );
        assert_eq!(
            settings(&parsed(&json!({
                "model": "claude-opus-6-0",
                "prd": {"model": "my-custom-model"},
            }))),
            [
                setting("my-custom-model", Effort::Xhigh),
                setting("claude-opus-6-0", Effort::High),
            ]
        );
    }

    #[test]
    fn blank_model_overrides_fail_naming_the_key() {
        for model in ["", " ", "\t\n"] {
            assert_eq!(
                error(&json!({ "model": model })),
                PropertiesError::Model {
                    key: "model".to_owned(),
                    error: ParseModelError::Blank,
                },
                "{model:?}"
            );
            assert_eq!(
                error(&json!({"prd": { "model": model }})),
                PropertiesError::Model {
                    key: "prd.model".to_owned(),
                    error: ParseModelError::Blank,
                },
                "{model:?}"
            );
        }
        assert_eq!(
            error(&json!({"prd": {"model": " "}})).to_string(),
            "invalid override 'prd.model': model must contain a non-whitespace character"
        );
    }

    #[test]
    fn invalid_task_wide_overrides_fail() {
        assert_eq!(
            error(&json!({"model": ""})),
            PropertiesError::Model {
                key: "model".to_owned(),
                error: ParseModelError::Blank,
            }
        );
        assert_eq!(
            error(&json!({"effort": "extreme"})),
            PropertiesError::Effort {
                key: "effort".to_owned(),
                error: ParseEffortError::new("extreme".to_owned()),
            }
        );
    }

    #[test]
    fn invalid_step_overrides_fail_for_every_step() {
        assert_eq!(
            error(&json!({"code": {"model": "  "}})),
            PropertiesError::Model {
                key: "code.model".to_owned(),
                error: ParseModelError::Blank,
            }
        );
        assert_eq!(
            error(&json!({"prd": {"effort": "HIGH"}})),
            PropertiesError::Effort {
                key: "prd.effort".to_owned(),
                error: ParseEffortError::new("HIGH".to_owned()),
            }
        );
    }

    #[test]
    fn invalid_task_wide_override_fails_even_when_step_overrides_it() {
        let err = error(&json!({"model": "", "prd": {"model": "claude-fable-5-1"}}));

        assert_eq!(
            err,
            PropertiesError::Model {
                key: "model".to_owned(),
                error: ParseModelError::Blank,
            }
        );
    }

    #[test]
    fn non_string_overrides_fail_with_their_json() {
        let cases = [
            (json!({"model": 5}), "model", "5"),
            (json!({"model": null}), "model", "null"),
            (
                json!({"prd": {"model": ["claude-fable-5-1"]}}),
                "prd.model",
                "[\"claude-fable-5-1\"]",
            ),
        ];

        for (properties, key, shown) in cases {
            assert_eq!(
                error(&properties),
                PropertiesError::ModelNotString {
                    key: key.to_owned(),
                    value: shown.to_owned(),
                }
            );
        }
        assert_eq!(
            error(&json!({"model": 5})).to_string(),
            "invalid override 'model': expected a string, got 5"
        );
        assert!(matches!(
            error(&json!({"effort": {"prd": "low"}})),
            PropertiesError::Effort { error, .. } if error.value == "{\"prd\":\"low\"}"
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
        let properties = parsed(&json!({"git_worktree": "feat-x", "branch": "main"}));

        assert_eq!(properties.worktree, Some("feat-x".parse().unwrap()));
        assert_eq!(
            properties.variables,
            variables(json!({"git_worktree": "feat-x", "branch": "main"}))
        );
    }

    #[test]
    fn absent_or_null_git_worktree_gives_no_worktree() {
        for properties in [json!({"name": "fix bug"}), json!({"git_worktree": null})] {
            assert_eq!(parsed(&properties).worktree, None, "{properties}");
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
                PropertiesError::WorktreeNotString(shown.to_owned())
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
                PropertiesError::Worktree(ParseWorktreeNameError {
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
