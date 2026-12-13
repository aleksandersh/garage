use std::fmt;

use serde_json::{Map, Value};

use crate::effort::Effort;
use crate::model::Model;
use crate::property_key::PropertyKey;

pub const MODEL_PROPERTY: &str = "model";
pub const EFFORT_PROPERTY: &str = "effort";
const SETTINGS: [&str; 2] = [MODEL_PROPERTY, EFFORT_PROPERTY];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Agent {
    Claude,
    Codex,
}

impl Agent {
    pub const ALL: [Self; 2] = [Self::Claude, Self::Codex];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|agent| agent.as_str() == name)
    }
}

impl fmt::Display for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentSettings {
    pub model: Option<Model>,
    pub effort: Option<Effort>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentPropertyError {
    #[error("invalid '{key}': expected an object, got {value}")]
    NotObject { key: String, value: String },
    #[error("invalid '{key}': '{agent}' may hold only '{MODEL_PROPERTY}' and '{EFFORT_PROPERTY}'")]
    UnknownKey { key: String, agent: Agent },
    #[error("invalid '{key}': expected a non-blank string, got {value}")]
    NotNonBlankString { key: String, value: String },
    #[error("'{key}' is no longer supported, use '{replacement}'")]
    Unsupported { key: String, replacement: String },
}

impl AgentPropertyError {
    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported { .. })
    }
}

pub fn agent_settings(
    path: &str,
    agent: Agent,
    value: &Value,
) -> Result<AgentSettings, AgentPropertyError> {
    let Value::Object(object) = value else {
        return Err(AgentPropertyError::NotObject {
            key: path.to_owned(),
            value: value.to_string(),
        });
    };
    let mut settings = AgentSettings::default();
    for (name, item) in object {
        let key = format!("{path}.{name}");
        match name.as_str() {
            MODEL_PROPERTY => settings.model = Some(non_blank(&key, item)?),
            EFFORT_PROPERTY => settings.effort = Some(non_blank(&key, item)?),
            _ => return Err(AgentPropertyError::UnknownKey { key, agent }),
        }
    }
    Ok(settings)
}

pub fn check_agent_properties(properties: &Value) -> Result<(), AgentPropertyError> {
    let Value::Object(properties) = properties else {
        return Ok(());
    };
    check_unsupported_settings(properties, "", Agent::Claude)?;
    for agent in Agent::ALL {
        if let Some(value) = properties.get(agent.as_str()) {
            agent_settings(agent.as_str(), agent, value)?;
        }
    }
    Ok(())
}

pub fn check_unsupported_settings(
    object: &Map<String, Value>,
    prefix: &str,
    agent: Agent,
) -> Result<(), AgentPropertyError> {
    match SETTINGS.into_iter().find(|name| object.contains_key(*name)) {
        Some(name) => Err(unsupported(prefix, name, agent)),
        None => Ok(()),
    }
}

pub fn check_agent_name(key: &PropertyKey) -> Result<bool, AgentPropertyError> {
    let top_level = key.top_level();
    if SETTINGS.contains(&top_level) {
        return Err(unsupported("", top_level, Agent::Claude));
    }
    let Some(agent) = Agent::from_name(top_level) else {
        return Ok(false);
    };
    if key.parents() == [top_level] && SETTINGS.contains(&key.name()) {
        Ok(true)
    } else {
        Err(AgentPropertyError::UnknownKey {
            key: key.to_string(),
            agent,
        })
    }
}

pub fn check_agent_key(key: &PropertyKey, value: &Value) -> Result<(), AgentPropertyError> {
    if key.parents().is_empty() && Agent::from_name(key.name()).is_some() && !value.is_object() {
        return Err(AgentPropertyError::NotObject {
            key: key.to_string(),
            value: value.to_string(),
        });
    }
    if check_agent_name(key)? {
        non_blank::<String>(&key.to_string(), value)?;
    }
    Ok(())
}

fn unsupported(prefix: &str, name: &str, agent: Agent) -> AgentPropertyError {
    AgentPropertyError::Unsupported {
        key: format!("{prefix}{name}"),
        replacement: format!("{prefix}{agent}.{name}"),
    }
}

fn non_blank<T: std::str::FromStr>(key: &str, value: &Value) -> Result<T, AgentPropertyError> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| AgentPropertyError::NotNonBlankString {
            key: key.to_owned(),
            value: value.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn key(text: &str) -> PropertyKey {
        text.parse().unwrap()
    }

    fn settings(model: Option<&str>, effort: Option<&str>) -> AgentSettings {
        AgentSettings {
            model: model.map(|model| model.parse().unwrap()),
            effort: effort.map(|effort| effort.parse().unwrap()),
        }
    }

    #[test]
    fn agents_are_named_after_their_executor() {
        assert_eq!(Agent::from_name("claude"), Some(Agent::Claude));
        assert_eq!(Agent::from_name("codex"), Some(Agent::Codex));
        for name in ["Claude", "cmd", "codex ", ""] {
            assert_eq!(Agent::from_name(name), None, "{name:?}");
        }
        assert_eq!(Agent::Codex.to_string(), "codex");
    }

    #[test]
    fn settings_hold_any_non_blank_model_and_effort() {
        assert_eq!(
            agent_settings("claude", Agent::Claude, &json!({})),
            Ok(AgentSettings::default())
        );
        assert_eq!(
            agent_settings(
                "review.codex",
                Agent::Codex,
                &json!({"model": "m2", "effort": "minimal"})
            ),
            Ok(settings(Some("m2"), Some("minimal")))
        );
        assert_eq!(
            agent_settings("claude", Agent::Claude, &json!({"effort": " Max "})),
            Ok(settings(None, Some(" Max ")))
        );
    }

    #[test]
    fn invalid_settings_name_the_key() {
        for (path, value, message) in [
            (
                "claude",
                json!("x"),
                r#"invalid 'claude': expected an object, got "x""#,
            ),
            (
                "review.codex",
                json!(null),
                "invalid 'review.codex': expected an object, got null",
            ),
            (
                "codex",
                json!({"sandbox": "read-only"}),
                "invalid 'codex.sandbox': 'codex' may hold only 'model' and 'effort'",
            ),
            (
                "review.claude",
                json!({"effort": ""}),
                r#"invalid 'review.claude.effort': expected a non-blank string, got """#,
            ),
            (
                "codex",
                json!({"model": 3}),
                "invalid 'codex.model': expected a non-blank string, got 3",
            ),
        ] {
            let agent = if path.ends_with("codex") {
                Agent::Codex
            } else {
                Agent::Claude
            };
            assert_eq!(
                agent_settings(path, agent, &value).unwrap_err().to_string(),
                message,
                "{path} = {value}"
            );
        }
    }

    #[test]
    fn task_properties_hold_only_valid_executor_settings() {
        for properties in [
            json!({}),
            json!({"claude": {}, "codex": {"model": "m1"}}),
            json!({"claude": {"model": "claude-opus-5-5", "effort": "turbo"}}),
            json!({"review": {"model": "x", "claude": {"sandbox": 1}}}),
            json!({"a": {"effort": 1}}),
            json!(null),
            json!([1]),
        ] {
            assert_eq!(check_agent_properties(&properties), Ok(()), "{properties}");
        }
        for (properties, message) in [
            (
                json!({"model": "x"}),
                "'model' is no longer supported, use 'claude.model'",
            ),
            (
                json!({"effort": "high"}),
                "'effort' is no longer supported, use 'claude.effort'",
            ),
            (
                json!({"claude": {"sandbox": "x"}}),
                "invalid 'claude.sandbox': 'claude' may hold only 'model' and 'effort'",
            ),
            (
                json!({"codex": "m1"}),
                r#"invalid 'codex': expected an object, got "m1""#,
            ),
            (
                json!({"claude": {"model": ""}}),
                r#"invalid 'claude.model': expected a non-blank string, got """#,
            ),
        ] {
            assert_eq!(
                check_agent_properties(&properties).unwrap_err().to_string(),
                message,
                "{properties}"
            );
        }
    }

    #[test]
    fn flat_settings_point_to_the_executor_key() {
        let object = json!({"model": "x", "notes": "n"});
        let object = object.as_object().unwrap();

        assert_eq!(
            check_unsupported_settings(object, "review.", Agent::Claude),
            Err(AgentPropertyError::Unsupported {
                key: "review.model".to_owned(),
                replacement: "review.claude.model".to_owned(),
            })
        );
        assert_eq!(
            check_unsupported_settings(json!({"effort": 1}).as_object().unwrap(), "", Agent::Codex)
                .unwrap_err()
                .to_string(),
            "'effort' is no longer supported, use 'codex.effort'"
        );
        assert!(
            check_unsupported_settings(object, "", Agent::Codex)
                .unwrap_err()
                .is_unsupported()
        );
        assert_eq!(
            check_unsupported_settings(json!({"notes": 1}).as_object().unwrap(), "", Agent::Codex),
            Ok(())
        );
    }

    #[test]
    fn only_model_and_effort_names_are_executor_settings() {
        for text in [
            "claude.model",
            "claude.effort",
            "codex.model",
            "codex.effort",
        ] {
            assert_eq!(check_agent_name(&key(text)), Ok(true), "{text}");
        }
        for text in ["prd_path", "review.model", "a.claude", "claudes.model"] {
            assert_eq!(check_agent_name(&key(text)), Ok(false), "{text}");
        }
        for (text, message) in [
            (
                "claude",
                "invalid 'claude': 'claude' may hold only 'model' and 'effort'",
            ),
            (
                "claude.sandbox",
                "invalid 'claude.sandbox': 'claude' may hold only 'model' and 'effort'",
            ),
            (
                "codex.model.x",
                "invalid 'codex.model.x': 'codex' may hold only 'model' and 'effort'",
            ),
            (
                "model",
                "'model' is no longer supported, use 'claude.model'",
            ),
            (
                "effort.x",
                "'effort' is no longer supported, use 'claude.effort'",
            ),
        ] {
            assert_eq!(
                check_agent_name(&key(text)).unwrap_err().to_string(),
                message,
                "{text}"
            );
        }
    }

    #[test]
    fn only_non_blank_settings_can_be_set() {
        assert_eq!(
            check_agent_key(&key("claude.model"), &json!("claude-opus-5-5")),
            Ok(())
        );
        assert_eq!(check_agent_key(&key("prd_path"), &json!("")), Ok(()));
        for (text, value, message) in [
            (
                "claude",
                json!("x"),
                r#"invalid 'claude': expected an object, got "x""#,
            ),
            (
                "codex",
                json!({"model": "m1"}),
                "invalid 'codex': 'codex' may hold only 'model' and 'effort'",
            ),
            (
                "codex.effort",
                json!(" "),
                r#"invalid 'codex.effort': expected a non-blank string, got " ""#,
            ),
            (
                "claude.model",
                json!(true),
                "invalid 'claude.model': expected a non-blank string, got true",
            ),
            (
                "model",
                json!("x"),
                "'model' is no longer supported, use 'claude.model'",
            ),
        ] {
            assert_eq!(
                check_agent_key(&key(text), &value).unwrap_err().to_string(),
                message,
                "{text}"
            );
        }
    }
}
