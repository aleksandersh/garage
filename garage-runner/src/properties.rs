use garage_common::{
    Agent, AgentPropertyError, AgentSettings, EFFORT_PROPERTY, MODEL_PROPERTY, RESERVED_PROPERTY,
    agent_settings, check_unsupported_settings,
};
use garage_workflow::Workflow;
use serde_json::{Map, Value};

const SETTING_KEYS: [&str; 4] = [
    MODEL_PROPERTY,
    EFFORT_PROPERTY,
    Agent::Claude.as_str(),
    Agent::Codex.as_str(),
];

pub fn variables(properties: Option<&Value>, workflow: &Workflow) -> Map<String, Value> {
    let mut variables = match properties {
        Some(Value::Object(properties)) => properties.clone(),
        _ => Map::new(),
    };
    variables.remove(RESERVED_PROPERTY);
    remove_settings(&mut variables);
    for step in workflow.steps() {
        if let Some(Value::Object(properties)) = variables.get_mut(step.name()) {
            remove_settings(properties);
        }
    }
    add_defaults(&mut variables, workflow.properties());
    variables
}

pub fn overrides(
    properties: Option<&Value>,
    step_name: &str,
    agent: Agent,
) -> Result<AgentSettings, AgentPropertyError> {
    let Some(Value::Object(properties)) = properties else {
        return Ok(AgentSettings::default());
    };
    let step = match properties.get(step_name) {
        Some(Value::Object(step)) => Some(step),
        _ => None,
    };
    check_unsupported_settings(properties, "", agent)?;
    if let Some(step) = step {
        check_unsupported_settings(step, &format!("{step_name}."), agent)?;
    }
    let task = settings(properties, agent.as_str(), agent)?;
    let step = match step {
        Some(step) => settings(step, &format!("{step_name}.{agent}"), agent)?,
        None => AgentSettings::default(),
    };
    Ok(AgentSettings {
        model: step.model.or(task.model),
        effort: step.effort.or(task.effort),
    })
}

fn settings(
    object: &Map<String, Value>,
    path: &str,
    agent: Agent,
) -> Result<AgentSettings, AgentPropertyError> {
    object.get(agent.as_str()).map_or_else(
        || Ok(AgentSettings::default()),
        |value| agent_settings(path, agent, value),
    )
}

fn remove_settings(properties: &mut Map<String, Value>) {
    for key in SETTING_KEYS {
        properties.remove(key);
    }
}

fn add_defaults(variables: &mut Map<String, Value>, defaults: &Map<String, Value>) {
    for (key, default) in defaults {
        match (variables.get_mut(key), default) {
            (None, _) => {
                variables.insert(key.clone(), default.clone());
            }
            (Some(Value::Object(own)), Value::Object(default)) => add_defaults(own, default),
            (Some(_), _) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const WORKFLOW_TOML: &str = r#"
[[steps]]
name = "prd"
claude.prompt = "Hi"

[[steps]]
name = "implement"
codex.prompt = "Hi"
"#;

    fn workflow() -> Workflow {
        Workflow::from_toml_str(WORKFLOW_TOML).unwrap()
    }

    fn resolved(properties: &Value, step: &str, agent: Agent) -> (Option<String>, Option<String>) {
        let settings = overrides(Some(properties), step, agent).unwrap();
        (
            settings.model.map(|model| model.to_string()),
            settings.effort.map(|effort| effort.to_string()),
        )
    }

    fn some(model: &str, effort: &str) -> (Option<String>, Option<String>) {
        (Some(model.to_owned()), Some(effort.to_owned()))
    }

    fn error(properties: &Value, step: &str, agent: Agent) -> AgentPropertyError {
        overrides(Some(properties), step, agent).unwrap_err()
    }

    fn object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(variables) => variables,
            other => panic!("expected an object, got {other}"),
        }
    }

    #[test]
    fn tasks_without_overrides_set_nothing() {
        for properties in [None, Some(json!(null)), Some(json!([1])), Some(json!({}))] {
            for agent in Agent::ALL {
                assert_eq!(
                    overrides(properties.as_ref(), "prd", agent),
                    Ok(AgentSettings::default()),
                    "{properties:?}"
                );
            }
        }
    }

    #[test]
    fn task_wide_overrides_apply_to_steps_of_their_executor() {
        let properties = json!({
            "claude": {"model": "t1", "effort": "low"},
            "codex": {"effort": "minimal"},
        });

        assert_eq!(
            resolved(&properties, "prd", Agent::Claude),
            some("t1", "low")
        );
        assert_eq!(
            resolved(&properties, "implement", Agent::Codex),
            (None, Some("minimal".to_owned()))
        );
    }

    #[test]
    fn step_overrides_win_over_task_wide_overrides_independently() {
        let properties = json!({
            "claude": {"model": "t1", "effort": "low"},
            "prd": {"claude": {"model": "r1"}},
            "implement": {"codex": {"model": "m2"}},
        });

        assert_eq!(
            resolved(&properties, "prd", Agent::Claude),
            some("r1", "low")
        );
        assert_eq!(
            resolved(&properties, "implement", Agent::Codex),
            (Some("m2".to_owned()), None)
        );
    }

    #[test]
    fn overrides_of_the_other_executor_are_neither_used_nor_checked() {
        let properties = json!({
            "claude": {"model": "t1", "effort": "low"},
            "prd": {"codex": {"model": ""}},
            "implement": {"claude": 5},
        });

        assert_eq!(
            resolved(&properties, "prd", Agent::Claude),
            some("t1", "low")
        );
        assert_eq!(
            resolved(&properties, "implement", Agent::Codex),
            (None, None)
        );
    }

    #[test]
    fn overrides_are_kept_exactly_as_written() {
        let properties = json!({"claude": {"model": " CLAUDE-OPUS-6-0 ", "effort": "turbo"}});

        assert_eq!(
            resolved(&properties, "prd", Agent::Claude),
            some(" CLAUDE-OPUS-6-0 ", "turbo")
        );
    }

    #[test]
    fn step_names_match_exactly() {
        let properties = json!({
            "PRD": {"claude": {"model": "x"}},
            "prd.claude": {"model": "y"},
            "prd ": {"claude": {"effort": "low"}},
        });

        assert_eq!(resolved(&properties, "prd", Agent::Claude), (None, None));
    }

    #[test]
    fn invalid_overrides_of_the_running_executor_name_the_key() {
        for (properties, step, agent, message) in [
            (
                json!({"review": {"claude": {"effort": ""}}}),
                "review",
                Agent::Claude,
                r#"invalid 'review.claude.effort': expected a non-blank string, got """#,
            ),
            (
                json!({"claude": "x"}),
                "review",
                Agent::Claude,
                r#"invalid 'claude': expected an object, got "x""#,
            ),
            (
                json!({"implement": {"codex": {"sandbox": "read-only"}}}),
                "implement",
                Agent::Codex,
                "invalid 'implement.codex.sandbox': 'codex' may hold only 'model' and 'effort'",
            ),
            (
                json!({"codex": {"model": 5}}),
                "implement",
                Agent::Codex,
                "invalid 'codex.model': expected a non-blank string, got 5",
            ),
        ] {
            let err = error(&properties, step, agent);

            assert!(!err.is_unsupported(), "{properties}");
            assert_eq!(err.to_string(), message, "{properties}");
        }
    }

    #[test]
    fn flat_settings_fail_pointing_to_the_executor_key() {
        for (properties, step, agent, message) in [
            (
                json!({"model": "x"}),
                "review",
                Agent::Claude,
                "'model' is no longer supported, use 'claude.model'",
            ),
            (
                json!({"review": {"model": "x"}}),
                "review",
                Agent::Claude,
                "'review.model' is no longer supported, use 'review.claude.model'",
            ),
            (
                json!({"implement": {"effort": "low"}, "codex": {"model": "m1"}}),
                "implement",
                Agent::Codex,
                "'implement.effort' is no longer supported, use 'implement.codex.effort'",
            ),
        ] {
            let err = error(&properties, step, agent);

            assert!(err.is_unsupported(), "{properties}");
            assert_eq!(err.to_string(), message, "{properties}");
        }
        assert_eq!(
            resolved(&json!({"other": {"model": "x"}}), "review", Agent::Claude),
            (None, None)
        );
    }

    #[test]
    fn executor_settings_are_not_variables() {
        let properties = json!({
            "claude": {"model": "t1"},
            "codex": {"effort": "low"},
            "model": "x",
            "effort": "y",
            "name": "Alice",
            "prd": {"claude": {"effort": "max"}, "model": "z", "notes": "n"},
            "implement": {"codex": {"model": "m2"}},
            "review": {"claude": {"model": "kept"}},
        });

        assert_eq!(
            variables(Some(&properties), &workflow()),
            object(json!({
                "name": "Alice",
                "prd": {"notes": "n"},
                "implement": {},
                "review": {"claude": {"model": "kept"}},
            }))
        );
    }

    #[test]
    fn reserved_garage_key_is_not_a_variable_but_nested_ones_are() {
        let properties = json!({"garage": {"task_id": 99}, "specs": {"garage": 1}});

        assert_eq!(
            variables(Some(&properties), &workflow()),
            object(json!({"specs": {"garage": 1}}))
        );
    }

    #[test]
    fn variables_are_read_without_validating_overrides() {
        let properties = json!({
            "claude": " ",
            "codex": {"sandbox": 1},
            "git_worktree": "-x",
            "prd": {"claude": 5, "notes": "short"},
        });

        assert_eq!(
            variables(Some(&properties), &workflow()),
            object(json!({"git_worktree": "-x", "prd": {"notes": "short"}}))
        );
    }

    const DEFAULTS_TOML: &str = r#"
[properties]
claude.model = "claude-opus-4-6"
codex.effort = "low"
git_base_branch = "origin/main"

[properties.git]
target_worktree = "../wt"

[properties.repo]
remote = "origin"
base_branch = "origin/main"

[properties.repo.ci]
retries = 3

[[steps]]
name = "prd"
claude.prompt = "Hi"
"#;

    fn defaults_workflow() -> Workflow {
        Workflow::from_toml_str(DEFAULTS_TOML).unwrap()
    }

    fn with_defaults(properties: Option<&Value>) -> Map<String, Value> {
        variables(properties, &defaults_workflow())
    }

    fn all_defaults() -> Map<String, Value> {
        object(json!({
            "git_base_branch": "origin/main",
            "git": {"target_worktree": "../wt"},
            "repo": {"remote": "origin", "base_branch": "origin/main", "ci": {"retries": 3}},
        }))
    }

    #[test]
    fn tasks_without_properties_get_every_default_but_no_executor_settings() {
        for properties in [
            None,
            Some(Value::Null),
            Some(json!([1, 2])),
            Some(json!("x")),
            Some(json!({})),
        ] {
            assert_eq!(
                with_defaults(properties.as_ref()),
                all_defaults(),
                "{properties:?}"
            );
        }
    }

    #[test]
    fn task_properties_win_over_defaults() {
        let merged = with_defaults(Some(&json!({
            "git_base_branch": "origin/dev",
            "user_name": "Alex",
        })));

        assert_eq!(merged["git_base_branch"], json!("origin/dev"));
        assert_eq!(merged["user_name"], json!("Alex"));
        assert_eq!(merged["git"], json!({"target_worktree": "../wt"}));
    }

    #[test]
    fn nested_objects_merge_with_task_values_winning_at_every_level() {
        let merged = with_defaults(Some(&json!({
            "repo": {"base_branch": "origin/dev", "branch": "feature", "ci": {"cache": true}},
        })));

        assert_eq!(
            merged["repo"],
            json!({
                "remote": "origin",
                "base_branch": "origin/dev",
                "branch": "feature",
                "ci": {"retries": 3, "cache": true},
            })
        );
    }

    #[test]
    fn non_object_values_replace_the_default_entirely() {
        let merged = with_defaults(Some(&json!({
            "repo": "none",
            "git_base_branch": {"name": "main"},
        })));

        assert_eq!(merged["repo"], json!("none"));
        assert_eq!(merged["git_base_branch"], json!({"name": "main"}));
        assert_eq!(
            with_defaults(Some(&json!({"repo": {"ci": [1]}})))["repo"]["ci"],
            json!([1])
        );
    }

    #[test]
    fn task_target_worktree_wins_over_the_default() {
        for (properties, merged) in [
            (
                json!({"git": {"target_worktree": "/work/own"}}),
                json!({"target_worktree": "/work/own"}),
            ),
            (json!({"git": {}}), json!({"target_worktree": "../wt"})),
            (json!({"repo": "x"}), json!({"target_worktree": "../wt"})),
        ] {
            assert_eq!(
                with_defaults(Some(&properties))["git"],
                merged,
                "{properties}"
            );
        }
    }

    #[test]
    fn stored_garage_key_stays_ignored_with_defaults() {
        assert_eq!(
            with_defaults(Some(&json!({"garage": {"task_id": 99}}))),
            all_defaults()
        );
    }

    #[test]
    fn git_worktree_is_an_ordinary_property() {
        for worktree in [
            json!("feat-x"),
            json!("-x"),
            json!(42),
            json!({"name": "x"}),
        ] {
            let properties = json!({"git_worktree": worktree, "branch": "main"});

            assert_eq!(
                variables(Some(&properties), &workflow()),
                object(json!({"git_worktree": worktree, "branch": "main"}))
            );
        }
    }
}
