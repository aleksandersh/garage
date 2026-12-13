use std::fmt;
use std::str::FromStr;

use serde_json::{Map, Value};

use crate::agent_property::{self, AgentPropertyError};
use crate::git_property::{self, GitPropertyError};

pub const RESERVED_PROPERTY: &str = "garage";
const PART_SEPARATOR: &str = ".";

pub fn has_reserved_property(properties: &Value) -> bool {
    properties
        .as_object()
        .is_some_and(|properties| properties.contains_key(RESERVED_PROPERTY))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PropertyKey {
    parents: Vec<String>,
    name: String,
}

impl PropertyKey {
    pub fn parents(&self) -> &[String] {
        &self.parents
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn top_level(&self) -> &str {
        self.parents.first().unwrap_or(&self.name)
    }

    pub fn is_reserved(&self) -> bool {
        self.top_level() == RESERVED_PROPERTY
    }

    pub fn parent_path(&self, depth: usize) -> String {
        self.parents[..depth].join(PART_SEPARATOR)
    }
}

impl fmt::Display for PropertyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for parent in &self.parents {
            write!(f, "{parent}{PART_SEPARATOR}")?;
        }
        f.write_str(&self.name)
    }
}

impl FromStr for PropertyKey {
    type Err = ParsePropertyKeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts: Vec<String> = s.split(PART_SEPARATOR).map(str::to_owned).collect();
        if parts.iter().any(String::is_empty) {
            return Err(ParsePropertyKeyError { key: s.to_owned() });
        }
        let name = parts.pop().expect("split yields at least one part");
        Ok(Self {
            parents: parts,
            name,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid property key '{key}': each '.'-separated part must be non-empty")]
pub struct ParsePropertyKeyError {
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SetPropertyError {
    #[error("properties are not a JSON object")]
    PropertiesNotObject,
    #[error("property '{0}' is not a JSON object")]
    PropertyNotObject(String),
    #[error(transparent)]
    Git(#[from] GitPropertyError),
    #[error(transparent)]
    Agent(#[from] AgentPropertyError),
}

pub fn set_properties<'a>(
    properties: Option<Value>,
    entries: impl IntoIterator<Item = (&'a PropertyKey, Value)>,
    project_directory: &str,
) -> Result<Value, SetPropertyError> {
    let mut root = match properties {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(properties)) => properties,
        Some(_) => return Err(SetPropertyError::PropertiesNotObject),
    };
    for (key, value) in entries {
        git_property::check_git_key(key, &value)?;
        agent_property::check_agent_key(key, &value)?;
        let value = match value {
            Value::String(path) if git_property::is_target_worktree_key(key) => {
                Value::String(git_property::resolve_path(project_directory, &path))
            }
            value => value,
        };
        set_in(&mut root, key, value)?;
    }
    Ok(Value::Object(root))
}

fn set_in(
    root: &mut Map<String, Value>,
    key: &PropertyKey,
    value: Value,
) -> Result<(), SetPropertyError> {
    let mut object = root;
    for (depth, parent) in key.parents().iter().enumerate() {
        let child = object
            .entry(parent.as_str())
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(child) = child else {
            return Err(SetPropertyError::PropertyNotObject(
                key.parent_path(depth + 1),
            ));
        };
        object = child;
    }
    object.insert(key.name().to_owned(), value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn key(text: &str) -> PropertyKey {
        text.parse().unwrap()
    }

    #[test]
    fn key_without_dots_is_a_top_level_name() {
        let key = key("prd_path");

        assert!(key.parents().is_empty(), "{:?}", key.parents());
        assert_eq!(key.name(), "prd_path");
        assert_eq!(key.top_level(), "prd_path");
    }

    #[test]
    fn dots_separate_nested_object_keys() {
        let key = key("a.b.c");

        assert_eq!(key.parents(), ["a", "b"]);
        assert_eq!(key.name(), "c");
        assert_eq!(key.top_level(), "a");
    }

    #[test]
    fn other_characters_stay_part_of_the_key() {
        for text in ["a[0]", r#"say "hi""#, r"back\slash", "$", "é", " ", "a b"] {
            let key = key(text);

            assert!(key.parents().is_empty(), "{text}");
            assert_eq!(key.name(), text);
        }
    }

    #[test]
    fn empty_parts_are_rejected() {
        for text in ["", ".", "specs.", ".specs", "specs..path", "a.b."] {
            assert_eq!(
                text.parse::<PropertyKey>(),
                Err(ParsePropertyKeyError {
                    key: text.to_owned()
                }),
                "{text:?}"
            );
        }
    }

    #[test]
    fn error_names_the_key_and_the_rule() {
        assert_eq!(
            "specs..path"
                .parse::<PropertyKey>()
                .unwrap_err()
                .to_string(),
            "invalid property key 'specs..path': each '.'-separated part must be non-empty"
        );
    }

    #[test]
    fn parent_path_joins_the_first_parents_with_dots() {
        let key = key("a.b.c.d");

        assert_eq!(key.parent_path(1), "a");
        assert_eq!(key.parent_path(3), "a.b.c");
    }

    #[test]
    fn display_joins_parts_with_dots() {
        for text in ["k", "specs.proposal_path", "a.b.c"] {
            assert_eq!(key(text).to_string(), text);
        }
    }

    #[test]
    fn garage_as_the_first_part_is_reserved() {
        for text in ["garage", "garage.key", "garage.task_id.x"] {
            assert!(key(text).is_reserved(), "{text}");
        }
        for text in [
            "git.branch",
            "specs.garage",
            "Garage",
            "garages",
            "x.garage.y",
        ] {
            assert!(!key(text).is_reserved(), "{text}");
        }
    }

    fn set(
        properties: Option<Value>,
        entries: &[(&str, Value)],
    ) -> Result<Value, SetPropertyError> {
        let keys: Vec<PropertyKey> = entries.iter().map(|(text, _)| key(text)).collect();
        set_properties(
            properties,
            keys.iter()
                .zip(entries.iter().map(|(_, value)| value.clone())),
            "/work/app",
        )
    }

    #[test]
    fn set_properties_creates_missing_objects_and_keeps_other_keys() {
        let result = set(
            Some(json!({"review": {"notes": "x"}, "a": 1})),
            &[
                ("review.has_issues", json!(true)),
                ("prd_path", json!("/p")),
            ],
        );

        assert_eq!(
            result,
            Ok(json!({"review": {"notes": "x", "has_issues": true}, "a": 1, "prd_path": "/p"}))
        );
    }

    #[test]
    fn set_properties_gives_a_task_without_properties_an_object() {
        for properties in [None, Some(Value::Null)] {
            assert_eq!(
                set(properties, &[("a.b", json!(3))]),
                Ok(json!({"a": {"b": 3}}))
            );
        }
    }

    #[test]
    fn set_properties_replaces_the_final_key_and_keeps_flat_dotted_keys() {
        assert_eq!(
            set(
                Some(json!({"review.has_issues": "old", "x": {"y": {"z": 1}}})),
                &[("review.has_issues", json!(true)), ("x.y", json!(2.5))],
            ),
            Ok(
                json!({"review.has_issues": "old", "review": {"has_issues": true}, "x": {"y": 2.5}})
            )
        );
    }

    #[test]
    fn set_properties_fails_on_a_value_on_the_path_that_is_not_an_object() {
        assert_eq!(
            set(
                Some(json!({"review": "x"})),
                &[("review.has_issues", json!(true))]
            ),
            Err(SetPropertyError::PropertyNotObject("review".to_owned()))
        );
        assert_eq!(
            set(Some(json!({"a": {"b": 1}})), &[("a.b.c", json!(true))]),
            Err(SetPropertyError::PropertyNotObject("a.b".to_owned()))
        );
        for properties in [json!([1]), json!("x"), json!(3)] {
            assert_eq!(
                set(Some(properties), &[("a", json!(1))]),
                Err(SetPropertyError::PropertiesNotObject)
            );
        }
    }

    #[test]
    fn set_properties_resolves_the_target_worktree_against_the_project_directory() {
        assert_eq!(
            set(
                Some(json!({"git": {"branch": "main"}, "dir": "../x"})),
                &[
                    ("git.target_worktree", json!("../wt/./a/")),
                    ("dir", json!("../y"))
                ],
            ),
            Ok(json!({"git": {"branch": "main", "target_worktree": "/work/wt/a"}, "dir": "../y"}))
        );
        assert_eq!(
            set(None, &[("git.target_worktree", json!("/work/wt"))]),
            Ok(json!({"git": {"target_worktree": "/work/wt"}}))
        );
    }

    #[test]
    fn set_properties_rejects_invalid_git_keys_and_values() {
        for (text, value) in [
            ("git", json!("x")),
            ("git", json!({"target_worktree": "../wt"})),
            ("git.branch", json!("main")),
            ("git.target_worktree.x", json!("y")),
            ("git.target_worktree", json!(" ")),
            ("git.target_worktree", json!(true)),
        ] {
            assert!(
                matches!(
                    set(Some(json!({"a": 1})), &[(text, value.clone())]),
                    Err(SetPropertyError::Git(_))
                ),
                "{text} = {value}"
            );
        }
    }

    #[test]
    fn set_properties_writes_executor_settings_and_rejects_invalid_ones() {
        assert_eq!(
            set(
                Some(json!({"claude": {"effort": "high"}, "a": 1})),
                &[("claude.model", json!("claude-opus-5-5"))],
            ),
            Ok(json!({"claude": {"effort": "high", "model": "claude-opus-5-5"}, "a": 1}))
        );
        for (text, value) in [
            ("claude", json!("x")),
            ("claude.sandbox", json!("x")),
            ("codex.model.x", json!("y")),
            ("codex.effort", json!(" ")),
            ("model", json!("x")),
            ("effort", json!("high")),
        ] {
            assert!(
                matches!(
                    set(Some(json!({"a": 1})), &[(text, value.clone())]),
                    Err(SetPropertyError::Agent(_))
                ),
                "{text} = {value}"
            );
        }
    }

    #[test]
    fn only_a_top_level_garage_key_is_reserved_in_properties() {
        assert!(has_reserved_property(&json!({"garage": 1})));
        assert!(has_reserved_property(
            &json!({"a": 1, "garage": {"task_id": 5}})
        ));
        for properties in [
            json!({}),
            json!({"a": {"garage": 1}}),
            json!(["garage"]),
            json!("garage"),
            json!(null),
        ] {
            assert!(!has_reserved_property(&properties), "{properties}");
        }
    }
}
