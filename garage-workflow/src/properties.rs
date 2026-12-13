use std::collections::HashMap;

use garage_common::{
    Agent, AgentPropertyError, AgentSettings, EFFORT_PROPERTY, GIT_PROPERTY, MODEL_PROPERTY,
    RESERVED_PROPERTY, TARGET_WORKTREE_PROPERTY, agent_settings, target_worktree,
};
use serde_json::{Map, Number, Value};

use crate::workflow::Violation;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DefaultProperties {
    pub claude: AgentSettings,
    pub codex: AgentSettings,
    pub variables: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PropertyProblem {
    #[error("no longer supported, use '{0}'")]
    Unsupported(String),
    #[error("'{0}' may hold only '{MODEL_PROPERTY}' and '{EFFORT_PROPERTY}'")]
    UnknownAgentKey(Agent),
    #[error("the '{RESERVED_PROPERTY}' key is reserved for Garage")]
    Reserved,
    #[error("key is the name of step #{0}; set the settings of a step in the step itself")]
    StepName(usize),
    #[error("expected a table, got {0}")]
    NotTable(String),
    #[error("'{GIT_PROPERTY}' may hold only '{TARGET_WORKTREE_PROPERTY}'")]
    UnknownGitKey,
    #[error("expected a non-blank string, got {0}")]
    NotNonBlankString(String),
    #[error("date and time values have no JSON equivalent")]
    Datetime,
    #[error("non-finite floats have no JSON equivalent")]
    NonFiniteFloat,
}

pub fn validate(
    table: toml::Table,
    first_step_by_name: &HashMap<&str, usize>,
) -> Result<DefaultProperties, Vec<Violation>> {
    let mut violations = Vec::new();
    let mut defaults = DefaultProperties::default();
    for (key, value) in table {
        if let Err((path, problem)) = defaults.add(&key, value, first_step_by_name) {
            violations.push(Violation::InvalidProperty {
                key: format!("{key}{path}"),
                problem,
            });
        }
    }
    if violations.is_empty() {
        Ok(defaults)
    } else {
        Err(violations)
    }
}

type Invalid = (String, PropertyProblem);

impl DefaultProperties {
    fn add(
        &mut self,
        key: &str,
        value: toml::Value,
        first_step_by_name: &HashMap<&str, usize>,
    ) -> Result<(), Invalid> {
        if key == RESERVED_PROPERTY {
            return Err(top_level(PropertyProblem::Reserved));
        }
        if [MODEL_PROPERTY, EFFORT_PROPERTY].contains(&key) {
            return Err(top_level(PropertyProblem::Unsupported(format!(
                "{}.{key}",
                Agent::Claude
            ))));
        }
        let value = to_json(value)?;
        if let Some(agent) = Agent::from_name(key) {
            let settings = parse_agent(agent, &value)?;
            match agent {
                Agent::Claude => self.claude = settings,
                Agent::Codex => self.codex = settings,
            }
            return Ok(());
        }
        if let Some(&index) = first_step_by_name.get(key) {
            return Err(top_level(PropertyProblem::StepName(index + 1)));
        }
        if key == GIT_PROPERTY {
            check_git(&value)?;
        }
        self.variables.insert(key.to_owned(), value);
        Ok(())
    }
}

fn top_level(problem: PropertyProblem) -> Invalid {
    (String::new(), problem)
}

fn to_json(value: toml::Value) -> Result<Value, Invalid> {
    match value {
        toml::Value::String(text) => Ok(Value::String(text)),
        toml::Value::Integer(number) => Ok(Value::from(number)),
        toml::Value::Float(number) => Number::from_f64(number)
            .map(Value::Number)
            .ok_or_else(|| top_level(PropertyProblem::NonFiniteFloat)),
        toml::Value::Boolean(flag) => Ok(Value::Bool(flag)),
        toml::Value::Datetime(_) => Err(top_level(PropertyProblem::Datetime)),
        toml::Value::Array(items) => items
            .into_iter()
            .enumerate()
            .map(|(index, item)| {
                to_json(item).map_err(|(path, problem)| (format!("[{index}]{path}"), problem))
            })
            .collect::<Result<_, _>>()
            .map(Value::Array),
        toml::Value::Table(table) => table
            .into_iter()
            .map(|(key, item)| {
                to_json(item)
                    .map(|item| (key.clone(), item))
                    .map_err(|(path, problem)| (format!(".{key}{path}"), problem))
            })
            .collect::<Result<_, _>>()
            .map(Value::Object),
    }
}

fn parse_agent(agent: Agent, value: &Value) -> Result<AgentSettings, Invalid> {
    let path = agent.as_str();
    agent_settings(path, agent, value).map_err(|error| match error {
        AgentPropertyError::NotObject { value, .. } => top_level(PropertyProblem::NotTable(value)),
        AgentPropertyError::UnknownKey { key, agent } => (
            relative(&key, path),
            PropertyProblem::UnknownAgentKey(agent),
        ),
        AgentPropertyError::NotNonBlankString { key, value } => (
            relative(&key, path),
            PropertyProblem::NotNonBlankString(value),
        ),
        AgentPropertyError::Unsupported { key, replacement } => (
            relative(&key, path),
            PropertyProblem::Unsupported(replacement),
        ),
    })
}

fn relative(key: &str, path: &str) -> String {
    key.strip_prefix(path).unwrap_or(key).to_owned()
}

fn check_git(value: &Value) -> Result<(), Invalid> {
    let Value::Object(git) = value else {
        return Err(top_level(PropertyProblem::NotTable(value.to_string())));
    };
    for (key, item) in git {
        let path = format!(".{key}");
        if key != TARGET_WORKTREE_PROPERTY {
            return Err((path, PropertyProblem::UnknownGitKey));
        }
        if target_worktree(item).is_err() {
            return Err((path, PropertyProblem::NotNonBlankString(item.to_string())));
        }
    }
    Ok(())
}
