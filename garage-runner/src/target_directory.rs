use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use garage_common::{
    GIT_PROPERTY, GitPropertyError, TARGET_WORKTREE_KEY, TARGET_WORKTREE_PROPERTY, claude_worktree,
    resolve_path, target_worktree,
};
use garage_executor::Request;
use serde_json::{Map, Value};

#[derive(Debug, thiserror::Error)]
pub enum TargetDirectoryError {
    #[error(transparent)]
    Invalid(#[from] GitPropertyError),
    #[error("{TARGET_WORKTREE_KEY} '{0}' does not exist")]
    Missing(String),
    #[error("{TARGET_WORKTREE_KEY} '{0}' is not a directory")]
    NotDirectory(String),
    #[error("{TARGET_WORKTREE_KEY} '{path}' cannot be accessed: {source}")]
    Inaccessible {
        path: String,
        #[source]
        source: io::Error,
    },
}

pub fn read(variables: &Map<String, Value>) -> Option<Value> {
    variables
        .get(GIT_PROPERTY)
        .and_then(|git| git.get(TARGET_WORKTREE_PROPERTY))
        .cloned()
}

pub fn place(
    request: &mut Request,
    target: Option<&Value>,
    project_dir: &Path,
) -> Result<(), TargetDirectoryError> {
    let Some(target) = target else {
        return Ok(());
    };
    let project = project_dir.to_string_lossy();
    let path = resolve_path(&project, target_worktree(target)?);
    match request {
        Request::Claude(claude) => match claude_worktree(&project, &path) {
            Some(name) => claude.worktree = Some(name),
            None => claude.dir = existing_directory(path)?,
        },
        Request::Codex(codex) => codex.dir = existing_directory(path)?,
        Request::Command(command) => command.dir = existing_directory(path)?,
    }
    Ok(())
}

fn existing_directory(path: String) -> Result<PathBuf, TargetDirectoryError> {
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_dir() => Ok(PathBuf::from(path)),
        Ok(_) => Err(TargetDirectoryError::NotDirectory(path)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Err(TargetDirectoryError::Missing(path))
        }
        Err(source) => Err(TargetDirectoryError::Inaccessible { path, source }),
    }
}

#[cfg(test)]
mod tests {
    use garage_executor::{ClaudeRequest, CodexRequest, CommandRequest};
    use serde_json::json;

    use super::*;

    fn claude(dir: &Path) -> Request {
        Request::Claude(ClaudeRequest::new("Hi".to_owned(), dir.to_owned()))
    }

    fn codex(dir: &Path) -> Request {
        Request::Codex(CodexRequest::new("Hi".to_owned(), dir.to_owned()))
    }

    fn command(dir: &Path) -> Request {
        Request::Command(CommandRequest {
            command: "pwd".to_owned(),
            dir: dir.to_owned(),
        })
    }

    fn worktree(request: &Request) -> Option<String> {
        match request {
            Request::Claude(claude) => claude.worktree.as_ref().map(ToString::to_string),
            Request::Codex(_) | Request::Command(_) => None,
        }
    }

    fn placed(
        mut request: Request,
        target: Option<&Value>,
        project: &Path,
    ) -> Result<Request, TargetDirectoryError> {
        place(&mut request, target, project).map(|()| request)
    }

    #[test]
    fn reads_the_merged_target_worktree() {
        let variables = |value: Value| value.as_object().unwrap().clone();

        assert_eq!(
            read(&variables(json!({"git": {"target_worktree": "/w"}}))),
            Some(json!("/w"))
        );
        for properties in [
            json!({}),
            json!({"git": {}}),
            json!({"git": "x"}),
            json!({"git_worktree": "feat-x"}),
        ] {
            assert_eq!(read(&variables(properties.clone())), None, "{properties}");
        }
    }

    #[test]
    fn without_a_target_the_request_stays_in_the_project_directory() {
        let project = Path::new("/p");
        for request in [claude(project), codex(project), command(project)] {
            assert_eq!(placed(request.clone(), None, project).unwrap(), request);
        }
    }

    #[test]
    fn claude_runs_in_the_project_directory_with_the_name_of_a_missing_claude_worktree() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        for (value, name) in [
            (
                json!(format!("{}/.claude/worktrees/feat-x", root.display())),
                "feat-x",
            ),
            (
                json!(format!("{}/.claude/worktrees/feat/x", root.display())),
                "feat/x",
            ),
            (json!("./.claude/worktrees/feat-x/"), "feat-x"),
        ] {
            let request = placed(claude(root), Some(&value), root).unwrap();

            assert_eq!(request.dir(), root, "{value}");
            assert_eq!(worktree(&request), Some(name.to_owned()), "{value}");
        }
    }

    #[test]
    fn command_and_codex_need_the_claude_worktree_directory_to_exist() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let path = format!("{}/.claude/worktrees/feat-x", root.display());

        for request in [codex(root), command(root)] {
            let err = placed(request, Some(&json!(path)), root).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("git.target_worktree '{path}' does not exist")
            );
        }

        fs::create_dir_all(&path).unwrap();
        for request in [codex(root), command(root)] {
            let request = placed(request, Some(&json!(path)), root).unwrap();
            assert_eq!(request.dir(), Path::new(&path));
            assert_eq!(worktree(&request), None);
        }
    }

    #[test]
    fn claude_starts_inside_other_existing_directories_without_a_worktree() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let other = tempfile::tempdir().unwrap();
        let invalid_name = format!("{}/.claude/worktrees/-x", root.display());
        let worktrees = format!("{}/.claude/worktrees", root.display());
        fs::create_dir_all(&invalid_name).unwrap();
        for path in [
            other.path().display().to_string(),
            invalid_name.clone(),
            worktrees.clone(),
        ] {
            for request in [claude(root), codex(root), command(root)] {
                let request = placed(request, Some(&json!(path)), root).unwrap();

                assert_eq!(request.dir(), Path::new(&path));
                assert_eq!(worktree(&request), None);
            }
        }
    }

    #[test]
    fn missing_ordinary_directories_fail_for_every_executor() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let other_project = format!("{}2/.claude/worktrees/x", root.display());
        for path in [
            format!("{}/.claude/worktrees/-x", root.display()),
            format!("{}/missing", root.display()),
            other_project,
        ] {
            for request in [claude(root), codex(root), command(root)] {
                let err = placed(request, Some(&json!(path)), root).unwrap_err();

                assert_eq!(
                    err.to_string(),
                    format!("git.target_worktree '{path}' does not exist")
                );
            }
        }
    }

    #[test]
    fn a_file_is_not_a_directory() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let file = root.join("notes.txt");
        fs::write(&file, "x").unwrap();
        let path = file.display().to_string();

        for request in [claude(root), codex(root), command(root)] {
            let err = placed(request, Some(&json!(path)), root).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("git.target_worktree '{path}' is not a directory")
            );
        }
    }

    #[test]
    fn a_path_through_a_file_cannot_be_accessed() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::write(root.join("notes.txt"), "x").unwrap();
        let path = format!("{}/notes.txt/inner", root.display());

        let err = placed(command(root), Some(&json!(path)), root).unwrap_err();
        assert!(
            err.to_string().starts_with(&format!(
                "git.target_worktree '{path}' cannot be accessed: "
            )),
            "{err}"
        );
    }

    #[test]
    fn relative_targets_are_resolved_against_the_project_directory() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("app");
        let wt = parent.path().join("wt");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&wt).unwrap();

        let request = placed(command(&root), Some(&json!("../wt/")), &root).unwrap();

        assert_eq!(request.dir(), wt);
    }

    #[test]
    fn invalid_stored_values_fail_with_their_json() {
        let project = Path::new("/p");
        for (value, shown) in [
            (json!(1), "1"),
            (json!(""), r#""""#),
            (json!(" "), r#"" ""#),
            (json!(null), "null"),
            (json!(["a"]), r#"["a"]"#),
        ] {
            for request in [claude(project), codex(project), command(project)] {
                let err = placed(request, Some(&value), project).unwrap_err();

                assert_eq!(
                    err.to_string(),
                    format!(
                        "invalid 'git.target_worktree': expected a non-blank string, got {shown}"
                    )
                );
            }
        }
    }
}
