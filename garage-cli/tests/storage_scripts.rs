mod support;

use std::fs;

use serde_json::Value;
use support::{run_cli, succeeds};
use tempfile::TempDir;

struct Db {
    dir: TempDir,
}

impl Db {
    fn new() -> Self {
        let db = Self {
            dir: TempDir::new().unwrap(),
        };
        let work = db.dir.path().join("work");
        fs::create_dir(&work).unwrap();
        db.ok(&[
            "projects",
            "add",
            "--name",
            "Test",
            "--directory",
            work.to_str().unwrap(),
        ]);
        db
    }

    fn ok(&self, args: &[&str]) -> Value {
        succeeds(&run_cli(self.dir.path(), &[], args))
    }

    fn task(&self, id: i64) -> Value {
        let tasks = self.ok(&["tasks", "get", "--id", &id.to_string()]);
        assert_eq!(tasks.as_array().unwrap().len(), 1, "{tasks}");
        tasks[0].clone()
    }

    fn finished_prd_task(&self) -> Value {
        let task = self.ok(&[
            "tasks",
            "add",
            "--project_id",
            "1",
            "--target_step",
            "prd",
            "--status",
            "ACTIVE",
        ]);
        self.ok(&[
            "tasks",
            "update",
            "--id",
            &task["id"].to_string(),
            "--status",
            "FINISHED",
        ])
    }

    fn finished_fast_development_task(&self) -> Value {
        let task = self.ok(&[
            "tasks",
            "add",
            "--project_id",
            "1",
            "--target_step",
            "fast_development",
            "--status",
            "ACTIVE",
        ]);
        self.ok(&[
            "tasks",
            "update",
            "--id",
            &task["id"].to_string(),
            "--status",
            "FINISHED",
        ])
    }

    fn run_script(&self, script_name: &str, args: &[&str]) -> std::process::Output {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let script = manifest_dir.join("../.scripts").join(script_name);
        let db_url = format!("sqlite:{}", self.dir.path().join("autopilot.db").display());
        std::process::Command::new("bash")
            .arg(script)
            .args(args)
            .env("GARAGE_DB_URL", &db_url)
            .output()
            .unwrap()
    }
}

fn script_content(name: &str) -> String {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(manifest_dir.join("../.scripts").join(name)).unwrap()
}

#[test]
fn add_prd_task_uses_proposal_path_metadata_key() {
    let content = script_content("add_prd_task.sh");

    assert!(
        content.contains("proposal_path"),
        "add_prd_task.sh should use proposal_path"
    );
    assert!(
        !content.contains("proposal_file"),
        "add_prd_task.sh should not use proposal_file"
    );
}

#[test]
fn add_fast_development_task_targets_fast_development() {
    let content = script_content("add_fast_development_task.sh");

    assert!(
        content.contains("fast_development"),
        "add_fast_development_task.sh should target fast_development"
    );
    assert!(
        !content.contains("fast-development"),
        "add_fast_development_task.sh should not use fast-development"
    );
}

#[test]
fn move_to_fast_development_targets_fast_development() {
    let content = script_content("move_to_fast_development.sh");

    assert!(
        content.contains("fast_development"),
        "move_to_fast_development.sh should target fast_development"
    );
    assert!(
        !content.contains("fast-development"),
        "move_to_fast_development.sh should not use fast-development"
    );
}

#[test]
fn execute_prd_updates_finished_prd_task_to_active_fast_development() {
    let db = Db::new();
    let task = db.finished_prd_task();
    let task_id = task["id"].to_string();

    let output = db.run_script("execute_prd.sh", &[&task_id]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let result: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(result["status"], "ACTIVE");
    assert_eq!(result["target_step"], "fast_development");
    let updated = db.task(task["id"].as_i64().unwrap());
    assert_eq!(updated["status"], "ACTIVE");
    assert_eq!(updated["target_step"], "fast_development");
}

#[test]
fn execute_prd_without_argument_prints_usage_and_exits_nonzero() {
    let db = Db::new();

    let output = db.run_script("execute_prd.sh", &[]);

    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("usage:"), "{stderr}");
}

#[test]
fn execute_prd_rejects_active_task_on_prd() {
    let db = Db::new();
    db.ok(&[
        "tasks",
        "add",
        "--project_id",
        "1",
        "--target_step",
        "prd",
        "--status",
        "ACTIVE",
    ]);

    let output = db.run_script("execute_prd.sh", &["1"]);

    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ACTIVE"), "{stderr}");
    assert!(stderr.contains("prd"), "{stderr}");
    let task = db.task(1);
    assert_eq!(task["status"], "ACTIVE");
    assert_eq!(task["target_step"], "prd");
}

#[test]
fn execute_prd_rejects_finished_task_on_fast_development() {
    let db = Db::new();
    let task = db.ok(&[
        "tasks",
        "add",
        "--project_id",
        "1",
        "--target_step",
        "fast_development",
        "--status",
        "ACTIVE",
    ]);
    db.ok(&[
        "tasks",
        "update",
        "--id",
        &task["id"].to_string(),
        "--status",
        "FINISHED",
    ]);

    let output = db.run_script("execute_prd.sh", &["1"]);

    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("FINISHED"), "{stderr}");
    assert!(stderr.contains("fast_development"), "{stderr}");
    let task = db.task(1);
    assert_eq!(task["status"], "FINISHED");
    assert_eq!(task["target_step"], "fast_development");
}

#[test]
fn execute_prd_rejects_missing_task() {
    let db = Db::new();

    let output = db.run_script("execute_prd.sh", &["999"]);

    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("999"), "{stderr}");
    assert!(stderr.contains("not found"), "{stderr}");
}

#[test]
fn git_commit_changes_updates_finished_fast_development_task() {
    let db = Db::new();
    let task = db.finished_fast_development_task();
    let task_id = task["id"].to_string();

    let output = db.run_script("git_commit_changes.sh", &[&task_id]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let result: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(result["status"], "ACTIVE");
    assert_eq!(result["target_step"], "git:commit_changes");
    let updated = db.task(task["id"].as_i64().unwrap());
    assert_eq!(updated["status"], "ACTIVE");
    assert_eq!(updated["target_step"], "git:commit_changes");
}

#[test]
fn git_commit_changes_without_argument_prints_usage_and_exits_nonzero() {
    let db = Db::new();

    let output = db.run_script("git_commit_changes.sh", &[]);

    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("usage:"), "{stderr}");
}

#[test]
fn git_commit_changes_rejects_active_task_on_fast_development() {
    let db = Db::new();
    db.ok(&[
        "tasks",
        "add",
        "--project_id",
        "1",
        "--target_step",
        "fast_development",
        "--status",
        "ACTIVE",
    ]);

    let output = db.run_script("git_commit_changes.sh", &["1"]);

    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ACTIVE"), "{stderr}");
    assert!(stderr.contains("fast_development"), "{stderr}");
    let task = db.task(1);
    assert_eq!(task["status"], "ACTIVE");
    assert_eq!(task["target_step"], "fast_development");
}

#[test]
fn git_commit_changes_rejects_finished_task_on_prd() {
    let db = Db::new();
    let task = db.finished_prd_task();

    let output = db.run_script("git_commit_changes.sh", &[&task["id"].to_string()]);

    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("FINISHED"), "{stderr}");
    assert!(stderr.contains("prd"), "{stderr}");
    let task = db.task(task["id"].as_i64().unwrap());
    assert_eq!(task["status"], "FINISHED");
    assert_eq!(task["target_step"], "prd");
}

#[test]
fn git_commit_changes_rejects_missing_task() {
    let db = Db::new();

    let output = db.run_script("git_commit_changes.sh", &["999"]);

    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("999"), "{stderr}");
    assert!(stderr.contains("not found"), "{stderr}");
}
