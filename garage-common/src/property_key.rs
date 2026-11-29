use std::fmt;
use std::str::FromStr;

use serde_json::Value;

pub const RESERVED_PROPERTY: &str = "garage";
pub const MODEL_PROPERTY: &str = "model";
pub const EFFORT_PROPERTY: &str = "effort";
pub const GIT_WORKTREE_PROPERTY: &str = "git_worktree";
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
