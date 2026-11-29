mod support;

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use support::{fails, run_cli, succeeds};
use tempfile::TempDir;

const PROJECT_KEYS: [&str; 4] = ["id", "name", "directory", "created_at"];
const TASK_KEYS: [&str; 9] = [
    "id",
    "project_id",
    "name",
    "status",
    "target_step",
    "passed_steps",
    "metadata",
    "created_at",
    "updated_at",
];

struct Db {
    dir: TempDir,
}

impl Db {
    fn new() -> Self {
        Self {
            dir: TempDir::new().unwrap(),
        }
    }

    fn subdir(&self, name: &str) -> String {
        let path = self.dir.path().join(name);
        fs::create_dir_all(&path).unwrap();
        path.canonicalize()
            .unwrap()
            .into_os_string()
            .into_string()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        succeeds(&run_cli(self.dir.path(), &[], args))
    }

    fn fails(&self, code: i32, args: &[&str]) -> String {
        fails(&run_cli(self.dir.path(), &[], args), code)
    }

    fn task(&self, id: i64) -> Value {
        let tasks = self.ok(&["tasks", "get", "--id", &id.to_string()]);
        assert_eq!(tasks.as_array().unwrap().len(), 1, "{tasks}");
        tasks[0].clone()
    }

    fn all_tasks(&self) -> Value {
        self.ok(&["tasks", "get"])
    }
}

fn assert_keys(object: &Value, expected: &[&str]) {
    let mut actual: Vec<&str> = object
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut expected = expected.to_vec();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected, "{object}");
}

fn assert_recent(seconds: &Value) {
    let now: i64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .try_into()
        .unwrap();
    let seconds = seconds.as_i64().unwrap();
    assert!((now - seconds).abs() <= 5, "{seconds} vs {now}");
}

fn without_timestamps(object: &Value) -> Value {
    let mut object = object.as_object().unwrap().clone();
    for key in ["created_at", "updated_at"] {
        if let Some(seconds) = object.remove(key) {
            assert_recent(&seconds);
        }
    }
    Value::Object(object)
}

fn ids(objects: &Value) -> Vec<i64> {
    objects
        .as_array()
        .unwrap()
        .iter()
        .map(|object| object["id"].as_i64().unwrap())
        .collect()
}

fn two_projects() -> Db {
    let db = Db::new();
    db.subdir("alpha");
    db.subdir("beta");
    db.ok(&["projects", "add", "--name", "Alpha", "--directory", "alpha"]);
    db.ok(&["projects", "add", "--name", "Beta", "--directory", "beta"]);
    db
}

fn three_tasks() -> Db {
    let db = two_projects();
    for project_id in ["1", "1", "2"] {
        db.ok(&["tasks", "add", "--project_id", project_id]);
    }
    db
}

fn one_task(metadata: &str) -> (Db, Value) {
    let db = two_projects();
    let task = db.ok(&[
        "tasks",
        "add",
        "--project_id",
        "1",
        "--name",
        "A",
        "--target_step",
        "s1",
        "--metadata",
        metadata,
    ]);
    (db, task)
}

#[test]
fn example_user_flow() {
    let db = Db::new();
    let dir = db.subdir("backend");

    let project = db.ok(&[
        "projects",
        "add",
        "--name",
        "Backend project",
        "--directory",
        "backend",
    ]);
    assert_eq!(
        without_timestamps(&project),
        json!({"id": 1, "name": "Backend project", "directory": dir})
    );

    let task = db.ok(&[
        "tasks",
        "add",
        "--project_id",
        "1",
        "--name",
        "Code review",
        "--target_step",
        "git_code_review",
        "--metadata",
        r#"{"git_branch": "feature-1"}"#,
    ]);
    assert_eq!(
        without_timestamps(&task),
        json!({
            "id": 1,
            "project_id": 1,
            "name": "Code review",
            "status": "DRAFT",
            "target_step": "git_code_review",
            "passed_steps": [],
            "metadata": {"git_branch": "feature-1"},
        })
    );

    let updated = db.ok(&["tasks", "update", "--id", "1", "--status", "ACTIVE"]);
    assert_eq!(
        without_timestamps(&updated),
        json!({
            "id": 1,
            "project_id": 1,
            "name": "Code review",
            "status": "ACTIVE",
            "target_step": "git_code_review",
            "passed_steps": [],
            "metadata": {"git_branch": "feature-1"},
        })
    );
}

#[test]
fn objects_have_exactly_the_contract_keys() {
    let (db, task) = one_task(r#"{"git_branch": "feature-1"}"#);

    assert_keys(&task, &TASK_KEYS);
    assert_eq!(task["metadata"]["git_branch"], "feature-1");
    for task in db.all_tasks().as_array().unwrap() {
        assert_keys(task, &TASK_KEYS);
    }
    for project in db.ok(&["projects", "get"]).as_array().unwrap() {
        assert_keys(project, &PROJECT_KEYS);
    }
    db.subdir("extra");
    assert_keys(
        &db.ok(&["projects", "add", "--directory", "extra"]),
        &PROJECT_KEYS,
    );
}

#[test]
fn flag_values_can_follow_an_equals_sign() {
    let db = Db::new();
    db.subdir("d1");
    db.subdir("d2");

    let spaced = db.ok(&["projects", "add", "--name", "Alpha", "--directory", "d1"]);
    let joined = db.ok(&["projects", "add", "--name=Alpha", "--directory", "d2"]);

    assert_eq!(spaced["name"], "Alpha");
    assert_eq!(joined["name"], "Alpha");
    db.ok(&["tasks", "add", "--project_id=2", "--status=ACTIVE"]);
    assert_eq!(
        db.ok(&["tasks", "get", "--project_id=2"]),
        db.ok(&["tasks", "get", "--project_id", "2"])
    );
}

#[test]
fn unknown_flags_and_commands_are_usage_errors() {
    let db = Db::new();
    let commands: [&[&str]; 3] = [
        &["projects", "add", "--title", "x"],
        &["projects", "remove"],
        &["tasks", "get", "--project-id", "1"],
    ];

    for command in commands {
        db.fails(2, command);
    }
    assert!(!db.dir.path().join("autopilot.db").exists());
}

#[test]
fn get_projects_from_empty_database_returns_empty_array() {
    let db = Db::new();
    assert_eq!(db.ok(&["projects", "get"]), json!([]));
}

#[test]
fn add_project_without_name() {
    let db = Db::new();
    let dir = db.subdir("work");

    let project = db.ok(&["projects", "add", "--directory", "work"]);

    assert_keys(&project, &PROJECT_KEYS);
    assert_eq!(project["name"], Value::Null);
    assert_eq!(project["directory"], dir.as_str());
    assert!(project["id"].is_i64());
    assert_recent(&project["created_at"]);
}

#[test]
fn add_project_without_directory_is_usage_error() {
    let db = Db::new();

    let stderr = db.fails(2, &["projects", "add", "--name", "Alpha"]);

    assert!(stderr.contains("--directory"), "{stderr}");
    assert!(!db.dir.path().join("autopilot.db").exists());
}

#[test]
fn add_project_with_directory_stores_canonical_path() {
    let db = Db::new();
    let sub = db.dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let canonical = sub.canonicalize().unwrap();

    let project = db.ok(&["projects", "add", "--name", "Alpha", "--directory", "sub"]);

    assert_eq!(project["directory"], canonical.to_str().unwrap());
    assert_eq!(db.ok(&["projects", "get"]), json!([project]));
}

#[test]
fn add_project_with_invalid_directory_is_usage_error() {
    let db = Db::new();
    fs::write(db.dir.path().join("file"), "").unwrap();

    for directory in ["missing", "file", ""] {
        let stderr = db.fails(2, &["projects", "add", "--directory", directory]);

        assert!(stderr.contains("--directory"), "{directory:?}: {stderr}");
    }
    assert!(!db.dir.path().join("autopilot.db").exists());
}

#[test]
fn get_projects_returns_all_in_id_order() {
    let db = two_projects();

    let projects = db.ok(&["projects", "get"]);

    assert_eq!(ids(&projects), [1, 2]);
    assert_eq!(projects[0]["name"], "Alpha");
    assert_eq!(projects[1]["name"], "Beta");
}

#[test]
fn get_project_by_id_returns_array_with_that_project() {
    let db = two_projects();

    let projects = db.ok(&["projects", "get", "--id", "2"]);

    assert_eq!(ids(&projects), [2]);
    assert_eq!(projects[0]["name"], "Beta");
}

#[test]
fn get_missing_project_returns_empty_array() {
    let db = two_projects();
    assert_eq!(db.ok(&["projects", "get", "--id", "42"]), json!([]));
}

#[test]
fn get_tasks_without_filters_returns_all_in_id_order() {
    let db = three_tasks();
    assert_eq!(ids(&db.all_tasks()), [1, 2, 3]);
}

#[test]
fn get_tasks_by_project() {
    let db = three_tasks();
    assert_eq!(ids(&db.ok(&["tasks", "get", "--project_id", "1"])), [1, 2]);
}

#[test]
fn get_task_by_id_returns_array() {
    let db = three_tasks();

    let tasks = db.ok(&["tasks", "get", "--id", "3"]);

    assert_eq!(ids(&tasks), [3]);
    assert_eq!(tasks[0]["project_id"], 2);
}

#[test]
fn get_tasks_filters_combine_with_and() {
    let db = three_tasks();
    assert_eq!(
        db.ok(&["tasks", "get", "--project_id", "1", "--id", "3"]),
        json!([])
    );
}

#[test]
fn get_missing_task_returns_empty_array() {
    let db = three_tasks();
    assert_eq!(db.ok(&["tasks", "get", "--id", "42"]), json!([]));
}

#[test]
fn add_task_with_defaults() {
    let db = two_projects();

    let task = db.ok(&["tasks", "add", "--project_id", "1"]);

    assert_eq!(
        without_timestamps(&task),
        json!({
            "id": 1,
            "project_id": 1,
            "name": null,
            "status": "DRAFT",
            "target_step": null,
            "passed_steps": [],
            "metadata": null,
        })
    );
    assert_eq!(task["created_at"], task["updated_at"]);
    assert_eq!(db.task(1), task);
}

#[test]
fn add_task_with_status() {
    let db = two_projects();

    let task = db.ok(&["tasks", "add", "--project_id", "1", "--status", "ACTIVE"]);

    assert_eq!(task["status"], "ACTIVE");
}

#[test]
fn add_task_without_project_id_is_usage_error() {
    let db = two_projects();

    let stderr = db.fails(2, &["tasks", "add", "--name", "x"]);

    assert!(stderr.contains("--project_id"), "{stderr}");
    assert_eq!(db.all_tasks(), json!([]));
}

#[test]
fn add_task_to_missing_project_fails() {
    let db = two_projects();

    let stderr = db.fails(1, &["tasks", "add", "--project_id", "999"]);

    assert!(stderr.contains("error: project 999 not found"), "{stderr}");
    assert_eq!(db.all_tasks(), json!([]));
}

#[test]
fn add_task_with_unknown_status_lists_allowed_values() {
    let db = two_projects();

    let stderr = db.fails(
        2,
        &["tasks", "add", "--project_id", "1", "--status", "DONE"],
    );

    assert!(
        stderr.contains("DRAFT, ACTIVE, FINISHED, CANCELLED"),
        "{stderr}"
    );
    assert_eq!(db.all_tasks(), json!([]));
}

#[test]
fn status_is_case_sensitive() {
    let db = two_projects();

    db.fails(
        2,
        &["tasks", "add", "--project_id", "1", "--status", "active"],
    );
    db.ok(&["tasks", "add", "--project_id", "1"]);
    db.fails(2, &["tasks", "update", "--id", "1", "--status", "active"]);

    assert_eq!(db.task(1)["status"], "DRAFT");
}

#[test]
fn add_task_with_invalid_metadata_is_usage_error() {
    let db = two_projects();

    let stderr = db.fails(
        2,
        &["tasks", "add", "--project_id", "1", "--metadata", "{bad"],
    );

    assert!(stderr.contains("--metadata"), "{stderr}");
    assert_eq!(db.all_tasks(), json!([]));
}

#[test]
fn ids_must_be_integers() {
    let db = two_projects();
    let commands: [&[&str]; 4] = [
        &["tasks", "add", "--project_id", "abc"],
        &["tasks", "get", "--id", "1.5"],
        &["tasks", "update", "--id", "x"],
        &["projects", "get", "--id", "one"],
    ];

    for command in commands {
        db.fails(2, command);
    }
    assert_eq!(db.all_tasks(), json!([]));
}

#[test]
fn metadata_round_trips_as_json_value() {
    let db = two_projects();

    for metadata in [
        json!({}),
        json!({"git_branch": "feature-1"}),
        json!([1, "two", null]),
        json!("text"),
        json!({"nested": {"a": [true, 1.5]}}),
    ] {
        let created = db.ok(&[
            "tasks",
            "add",
            "--project_id",
            "1",
            "--metadata",
            &metadata.to_string(),
        ]);
        assert_eq!(created["metadata"], metadata);
        assert_eq!(
            db.task(created["id"].as_i64().unwrap())["metadata"],
            metadata
        );
    }
}

#[test]
fn update_changes_only_given_fields() {
    let (db, before) = one_task(r#"{"a": 1}"#);

    let updated = db.ok(&["tasks", "update", "--id", "1", "--target_step", "s2"]);

    assert_eq!(updated["target_step"], "s2");
    assert_eq!(updated["passed_steps"], before["passed_steps"]);
    assert_eq!(updated["name"], "A");
    assert_eq!(updated["project_id"], before["project_id"]);
    assert_eq!(updated["status"], before["status"]);
    assert_eq!(updated["metadata"], before["metadata"]);
    assert_eq!(updated["created_at"], before["created_at"]);
    assert!(updated["updated_at"].as_i64() >= before["updated_at"].as_i64());
    assert_eq!(db.task(1), updated);
}

#[test]
fn update_replaces_and_resets_passed_steps() {
    let (db, before) = one_task("{}");

    let updated = db.ok(&[
        "tasks",
        "update",
        "--id",
        "1",
        "--passed_steps",
        r#"["create_worktree", "checkout_branch"]"#,
    ]);

    assert_eq!(
        updated["passed_steps"],
        json!(["create_worktree", "checkout_branch"])
    );
    assert_eq!(updated["target_step"], before["target_step"]);
    assert_eq!(db.task(1), updated);

    let renamed = db.ok(&["tasks", "update", "--id", "1", "--target_step", "s2"]);
    assert_eq!(renamed["passed_steps"], updated["passed_steps"]);

    let reset = db.ok(&["tasks", "update", "--id", "1", "--passed_steps", "[]"]);
    assert_eq!(reset["passed_steps"], json!([]));
    assert_eq!(db.task(1), reset);
}

#[test]
fn invalid_passed_steps_are_usage_errors() {
    let (db, before) = one_task("{}");

    for passed_steps in [
        "",
        "create_worktree",
        r#""create_worktree""#,
        "[1]",
        "{}",
        "[null]",
    ] {
        let stderr = db.fails(
            2,
            &[
                "tasks",
                "update",
                "--id",
                "1",
                "--passed_steps",
                passed_steps,
            ],
        );

        assert!(
            stderr.contains("--passed_steps"),
            "{passed_steps:?}: {stderr}"
        );
    }
    assert_eq!(db.task(1), before);
}

#[test]
fn step_option_is_gone_and_add_takes_no_passed_steps() {
    let (db, before) = one_task("{}");

    for args in [
        &["tasks", "add", "--project_id", "1", "--step", "s1"][..],
        &["tasks", "update", "--id", "1", "--step", "s2"],
        &["tasks", "add", "--project_id", "1", "--passed_steps", "[]"],
    ] {
        let stderr = db.fails(2, args);

        assert!(stderr.contains("unexpected argument"), "{args:?}: {stderr}");
    }
    assert_eq!(db.all_tasks(), json!([before]));
}

#[test]
fn update_replaces_metadata() {
    let (db, _) = one_task(r#"{"a": 1}"#);

    let updated = db.ok(&["tasks", "update", "--id", "1", "--metadata", r#"{"b": 2}"#]);

    assert_eq!(updated["metadata"], json!({"b": 2}));
    assert_eq!(db.task(1)["metadata"], json!({"b": 2}));
}

#[test]
fn update_allows_any_status_transition() {
    let (db, _) = one_task("{}");
    db.ok(&["tasks", "update", "--id", "1", "--status", "FINISHED"]);

    let updated = db.ok(&["tasks", "update", "--id", "1", "--status", "DRAFT"]);

    assert_eq!(updated["status"], "DRAFT");
}

#[test]
fn update_moves_task_to_another_project() {
    let (db, _) = one_task("{}");

    let updated = db.ok(&["tasks", "update", "--id", "1", "--project_id", "2"]);

    assert_eq!(updated["project_id"], 2);
    assert_eq!(ids(&db.ok(&["tasks", "get", "--project_id", "2"])), [1]);
}

#[test]
fn update_with_only_id_changes_nothing() {
    let (db, before) = one_task(r#"{"a": 1}"#);

    let returned = db.ok(&["tasks", "update", "--id", "1"]);

    assert_eq!(returned, before);
    assert_eq!(db.task(1), before);
}

#[test]
fn update_without_id_is_usage_error() {
    let (db, before) = one_task("{}");

    let stderr = db.fails(2, &["tasks", "update", "--target_step", "s2"]);

    assert!(stderr.contains("--id"), "{stderr}");
    assert_eq!(db.task(1), before);
}

#[test]
fn update_missing_task_fails() {
    let (db, _) = one_task("{}");

    let stderr = db.fails(1, &["tasks", "update", "--id", "42", "--target_step", "s2"]);

    assert!(stderr.contains("error: task 42 not found"), "{stderr}");
}

#[test]
fn update_to_missing_project_fails_and_keeps_task() {
    let (db, before) = one_task("{}");

    let stderr = db.fails(
        1,
        &[
            "tasks",
            "update",
            "--id",
            "1",
            "--project_id",
            "999",
            "--target_step",
            "s2",
        ],
    );

    assert!(stderr.contains("error: project 999 not found"), "{stderr}");
    assert_eq!(db.task(1), before);
}

#[test]
fn add_property_keeps_other_keys() {
    let (db, before) = one_task(r#"{"branch": "main"}"#);

    let updated = db.ok(&[
        "tasks",
        "add-property",
        "--id",
        "1",
        "--key",
        "prd_path",
        "/path/to/prd.md",
    ]);

    assert_keys(&updated, &TASK_KEYS);
    assert_eq!(
        updated["metadata"],
        json!({"branch": "main", "prd_path": "/path/to/prd.md"})
    );
    assert_eq!(updated["name"], before["name"]);
    assert_eq!(updated["target_step"], before["target_step"]);
    assert_eq!(updated["passed_steps"], before["passed_steps"]);
    assert_eq!(updated["status"], before["status"]);
    assert_eq!(updated["created_at"], before["created_at"]);
    assert!(updated["updated_at"].as_i64() >= before["updated_at"].as_i64());
    assert_eq!(db.task(1), updated);
}

#[test]
fn add_property_overwrites_existing_key() {
    let (db, _) = one_task(r#"{"prd_path": "/old.md"}"#);

    let updated = db.ok(&[
        "tasks",
        "add-property",
        "--id",
        "1",
        "--key",
        "prd_path",
        "/new.md",
    ]);

    assert_eq!(updated["metadata"], json!({"prd_path": "/new.md"}));
    assert_eq!(db.task(1), updated);
}

#[test]
fn add_property_creates_missing_metadata() {
    let db = two_projects();
    db.ok(&["tasks", "add", "--project_id", "1"]);

    let updated = db.ok(&[
        "tasks",
        "add-property",
        "--id",
        "1",
        "--key",
        "prd_path",
        "/path/to/prd.md",
    ]);

    assert_eq!(updated["metadata"], json!({"prd_path": "/path/to/prd.md"}));
    assert_eq!(db.task(1), updated);
}

#[test]
fn add_property_stores_value_as_string() {
    let (db, _) = one_task("{}");

    for value in ["42", "true", "null", r#"{"a": 1}"#, ""] {
        let updated = db.ok(&["tasks", "add-property", "--id", "1", "--key", "k", value]);

        assert_eq!(updated["metadata"], json!({"k": value}), "{value:?}");
    }
}

#[test]
fn add_property_to_missing_task_fails() {
    let (db, before) = one_task("{}");

    let stderr = db.fails(
        1,
        &["tasks", "add-property", "--id", "999", "--key", "k", "v"],
    );

    assert!(stderr.contains("error: task 999 not found"), "{stderr}");
    assert_eq!(db.task(1), before);
}

#[test]
fn add_property_to_non_object_metadata_fails() {
    let (db, before) = one_task("[1, 2]");

    let stderr = db.fails(
        1,
        &["tasks", "add-property", "--id", "1", "--key", "k", "v"],
    );

    assert!(
        stderr.contains("error: metadata of task 1 is not a JSON object"),
        "{stderr}"
    );
    assert_eq!(db.task(1), before);
}

#[test]
fn add_property_without_id_key_or_value_is_usage_error() {
    let (db, before) = one_task("{}");
    let commands: [(&[&str], &str); 4] = [
        (&["tasks", "add-property", "--key", "k", "v"], "--id"),
        (&["tasks", "add-property", "--id", "1", "v"], "--key"),
        (
            &["tasks", "add-property", "--id", "1", "--key", "k"],
            "<VALUE>",
        ),
        (
            &["tasks", "add-property", "--id", "x", "--key", "k", "v"],
            "--id",
        ),
    ];

    for (command, missing) in commands {
        let stderr = db.fails(2, command);

        assert!(stderr.contains(missing), "{command:?}: {stderr}");
    }
    assert_eq!(db.task(1), before);
}
