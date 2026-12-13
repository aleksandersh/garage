use serde_json::{Map, Value};

use crate::property_key::PropertyKey;
use crate::worktree_name::WorktreeName;

pub const GIT_PROPERTY: &str = "git";
pub const TARGET_WORKTREE_PROPERTY: &str = "target_worktree";
pub const TARGET_WORKTREE_KEY: &str = "git.target_worktree";

const PATH_SEPARATOR: char = '/';
const CURRENT_SEGMENT: &str = ".";
const PARENT_SEGMENT: &str = "..";
const CLAUDE_WORKTREES: [&str; 2] = [".claude", "worktrees"];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitPropertyError {
    #[error("invalid '{GIT_PROPERTY}': expected an object, got {0}")]
    NotObject(String),
    #[error("invalid '{0}': '{GIT_PROPERTY}' may hold only '{TARGET_WORKTREE_PROPERTY}'")]
    UnknownKey(String),
    #[error("invalid '{TARGET_WORKTREE_KEY}': expected a non-blank string, got {0}")]
    InvalidTargetWorktree(String),
}

pub fn target_worktree(value: &Value) -> Result<&str, GitPropertyError> {
    match value {
        Value::String(text) if !text.trim().is_empty() && !text.contains('\0') => Ok(text),
        other => Err(GitPropertyError::InvalidTargetWorktree(other.to_string())),
    }
}

pub fn check_git_property(properties: &Value) -> Result<(), GitPropertyError> {
    let Some(git) = properties.get(GIT_PROPERTY) else {
        return Ok(());
    };
    let git = git_object(git)?;
    if let Some(key) = git.keys().find(|key| *key != TARGET_WORKTREE_PROPERTY) {
        return Err(GitPropertyError::UnknownKey(format!(
            "{GIT_PROPERTY}.{key}"
        )));
    }
    git.get(TARGET_WORKTREE_PROPERTY)
        .map_or(Ok(()), |value| target_worktree(value).map(drop))
}

pub fn check_git_key(key: &PropertyKey, value: &Value) -> Result<(), GitPropertyError> {
    if key.top_level() != GIT_PROPERTY {
        return Ok(());
    }
    if is_target_worktree_key(key) {
        return target_worktree(value).map(drop);
    }
    if key.parents().is_empty() {
        git_object(value)?;
    }
    Err(GitPropertyError::UnknownKey(key.to_string()))
}

pub fn is_target_worktree_key(key: &PropertyKey) -> bool {
    key.parents() == [GIT_PROPERTY] && key.name() == TARGET_WORKTREE_PROPERTY
}

pub fn resolve_git_property(properties: &mut Value, project_directory: &str) {
    let target = properties
        .get_mut(GIT_PROPERTY)
        .and_then(|git| git.get_mut(TARGET_WORKTREE_PROPERTY));
    if let Some(Value::String(path)) = target {
        *path = resolve_path(project_directory, path);
    }
}

pub fn resolve_path(project_directory: &str, value: &str) -> String {
    let joined = if value.starts_with(PATH_SEPARATOR) {
        value.to_owned()
    } else {
        format!("{project_directory}{PATH_SEPARATOR}{value}")
    };
    let segments = normal_segments(&joined);
    let mut path = String::with_capacity(joined.len());
    for segment in &segments {
        path.push(PATH_SEPARATOR);
        path.push_str(segment);
    }
    if path.is_empty() {
        path.push(PATH_SEPARATOR);
    }
    path
}

pub fn claude_worktree(project_directory: &str, directory: &str) -> Option<WorktreeName> {
    let project = normal_segments(project_directory);
    let path = normal_segments(directory);
    let rest = path.strip_prefix(project.as_slice())?;
    let name = rest.strip_prefix(CLAUDE_WORKTREES.as_slice())?;
    if name.is_empty() {
        return None;
    }
    name.join("/").parse().ok()
}

fn normal_segments(path: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    for segment in path.split(PATH_SEPARATOR) {
        match segment {
            "" | CURRENT_SEGMENT => {}
            PARENT_SEGMENT => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    segments
}

fn git_object(value: &Value) -> Result<&Map<String, Value>, GitPropertyError> {
    value
        .as_object()
        .ok_or_else(|| GitPropertyError::NotObject(value.to_string()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn key(text: &str) -> PropertyKey {
        text.parse().unwrap()
    }

    #[test]
    fn relative_values_are_resolved_against_the_project_directory() {
        for (value, resolved) in [
            ("../wt", "/work/wt"),
            ("./.claude/worktrees/x/", "/work/app/.claude/worktrees/x"),
            ("wt", "/work/app/wt"),
            ("~/wt", "/work/app/~/wt"),
            ("$HOME/wt", "/work/app/$HOME/wt"),
            ("../../../../x", "/x"),
            (".", "/work/app"),
        ] {
            assert_eq!(resolve_path("/work/app", value), resolved, "{value}");
        }
    }

    #[test]
    fn absolute_values_are_normalised_lexically() {
        for (value, resolved) in [
            ("/work//wt/./a/../b/", "/work/wt/b"),
            ("/work/wt", "/work/wt"),
            ("/../x", "/x"),
            ("/", "/"),
            ("//", "/"),
            ("/a/..", "/"),
            ("/a/b/../../..", "/"),
            ("/a/.../b", "/a/.../b"),
        ] {
            assert_eq!(resolve_path("/work/app", value), resolved, "{value}");
        }
    }

    #[test]
    fn normalised_absolute_values_are_kept_unchanged() {
        for value in ["/work/wt", "/p/.claude/worktrees/feat-x", "/a b/c~"] {
            assert_eq!(resolve_path("/elsewhere", value), value);
        }
    }

    #[test]
    fn recognises_claude_worktrees_inside_the_project_directory() {
        for (directory, name) in [
            ("/p/.claude/worktrees/feat-x", "feat-x"),
            ("/p/.claude/worktrees/feat/x", "feat/x"),
            ("/p//.claude/./worktrees/feat-x/", "feat-x"),
        ] {
            assert_eq!(
                claude_worktree("/p", directory).map(|name| name.to_string()),
                Some(name.to_owned()),
                "{directory}"
            );
        }
        assert_eq!(
            claude_worktree("/p/", "/p/.claude/worktrees/x").map(|name| name.to_string()),
            Some("x".to_owned())
        );
    }

    #[test]
    fn other_directories_are_not_claude_worktrees() {
        for directory in [
            "/p/.claude/worktrees",
            "/p/.claude/worktrees/-x",
            "/p/.claude/worktrees/a.lock",
            "/p/.claude/worktrees/.git",
            "/p2/.claude/worktrees/x",
            "/p/.claude/other/x",
            "/p/x/.claude/worktrees/y",
            "/pp/.claude/worktrees/x",
            "/work/wt-1",
            "/",
        ] {
            assert_eq!(claude_worktree("/p", directory), None, "{directory}");
        }
    }

    #[test]
    fn target_worktree_must_be_a_non_blank_string_without_nul() {
        assert_eq!(target_worktree(&json!("/work/wt")), Ok("/work/wt"));
        assert_eq!(target_worktree(&json!("../wt")), Ok("../wt"));
        for value in [
            json!(""),
            json!("  "),
            json!("\t\n"),
            json!("a\u{0}b"),
            json!(null),
            json!(1),
            json!(true),
            json!(["a"]),
            json!({"a": 1}),
        ] {
            assert_eq!(
                target_worktree(&value),
                Err(GitPropertyError::InvalidTargetWorktree(value.to_string())),
                "{value}"
            );
        }
        assert_eq!(
            target_worktree(&json!(1)).unwrap_err().to_string(),
            "invalid 'git.target_worktree': expected a non-blank string, got 1"
        );
    }

    #[test]
    fn git_property_holds_only_a_valid_target_worktree() {
        for properties in [
            json!({}),
            json!({"git": {}}),
            json!({"git": {"target_worktree": "../wt"}}),
            json!({"a": {"git": 1}}),
            json!(null),
            json!("x"),
        ] {
            assert_eq!(check_git_property(&properties), Ok(()), "{properties}");
        }
        for (properties, message) in [
            (
                json!({"git": "x"}),
                r#"invalid 'git': expected an object, got "x""#,
            ),
            (
                json!({"git": null}),
                "invalid 'git': expected an object, got null",
            ),
            (
                json!({"git": {"branch": "main"}}),
                "invalid 'git.branch': 'git' may hold only 'target_worktree'",
            ),
            (
                json!({"git": {"target_worktree": ""}}),
                r#"invalid 'git.target_worktree': expected a non-blank string, got """#,
            ),
            (
                json!({"git": {"target_worktree": "  "}}),
                r#"invalid 'git.target_worktree': expected a non-blank string, got "  ""#,
            ),
            (
                json!({"git": {"target_worktree": null}}),
                "invalid 'git.target_worktree': expected a non-blank string, got null",
            ),
            (
                json!({"git": {"target_worktree": 1}}),
                "invalid 'git.target_worktree': expected a non-blank string, got 1",
            ),
        ] {
            assert_eq!(
                check_git_property(&properties).unwrap_err().to_string(),
                message,
                "{properties}"
            );
        }
    }

    #[test]
    fn only_the_target_worktree_key_can_be_set_under_git() {
        assert_eq!(
            check_git_key(&key("git.target_worktree"), &json!("/work/wt")),
            Ok(())
        );
        for text in ["prd_path", "git_branch", "a.git", "gitx.branch"] {
            assert_eq!(check_git_key(&key(text), &json!("")), Ok(()), "{text}");
        }
        for (text, value, message) in [
            (
                "git",
                json!("x"),
                r#"invalid 'git': expected an object, got "x""#,
            ),
            (
                "git",
                json!({"target_worktree": "../wt"}),
                "invalid 'git': 'git' may hold only 'target_worktree'",
            ),
            (
                "git.branch",
                json!("main"),
                "invalid 'git.branch': 'git' may hold only 'target_worktree'",
            ),
            (
                "git.target_worktree.x",
                json!("y"),
                "invalid 'git.target_worktree.x': 'git' may hold only 'target_worktree'",
            ),
            (
                "git.target_worktree",
                json!(""),
                r#"invalid 'git.target_worktree': expected a non-blank string, got """#,
            ),
            (
                "git.target_worktree",
                json!(" "),
                r#"invalid 'git.target_worktree': expected a non-blank string, got " ""#,
            ),
        ] {
            assert_eq!(
                check_git_key(&key(text), &value).unwrap_err().to_string(),
                message,
                "{text}"
            );
        }
    }

    #[test]
    fn resolves_only_a_string_target_worktree() {
        let mut properties = json!({"git": {"target_worktree": "../wt"}, "other": "../x"});
        resolve_git_property(&mut properties, "/work/app");
        assert_eq!(
            properties,
            json!({"git": {"target_worktree": "/work/wt"}, "other": "../x"})
        );

        for properties in [json!({"git": {}}), json!({"git": "x"}), json!({"a": 1})] {
            let mut resolved = properties.clone();
            resolve_git_property(&mut resolved, "/work/app");
            assert_eq!(resolved, properties);
        }
    }

    #[test]
    fn recognises_the_target_worktree_key() {
        assert!(is_target_worktree_key(&key("git.target_worktree")));
        for text in [
            "git",
            "target_worktree",
            "git.target_worktree.x",
            "a.git.target_worktree",
        ] {
            assert!(!is_target_worktree_key(&key(text)), "{text}");
        }
    }
}
