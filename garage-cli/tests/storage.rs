mod support;

use std::fs;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{TimeDelta, Utc};
use garage_common::StorageConfig;
use garage_storage::Storage;
use serde_json::{Value, json};
use support::{fails, run_cli, sqlite_url, succeeds};
use tempfile::TempDir;

const PROJECT_KEYS: [&str; 4] = ["id", "name", "directory", "created_at"];
const TASK_KEYS: [&str; 10] = [
    "id",
    "project_id",
    "name",
    "status",
    "target_step",
    "passed_steps",
    "properties",
    "created_at",
    "updated_at",
    "next_process_at",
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

    fn set_property(&self, key: &str, value: &str) -> Value {
        self.ok(&["tasks", "set-property", "--id", "1", "--key", key, value])
    }

    fn properties(&self, id: i64) -> Value {
        self.task(id)["properties"].clone()
    }

    async fn store_legacy_tasks(&self, properties: &[Value]) {
        let directory = self.subdir("old");
        self.ok(&["projects", "add", "--directory", &directory]);
        let url = sqlite_url(&self.dir.path().join("garage.db"));
        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        for properties in properties {
            sqlx::query(
                "INSERT INTO tasks (
                    project_id, status, passed_steps, properties, created_at, updated_at,
                    next_process_at
                 )
                 VALUES (1, 'DRAFT', jsonb('[]'), jsonb(?1), 1700000000, 1700000000, 1700000000)",
            )
            .bind(properties.to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;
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
    for key in ["created_at", "updated_at", "next_process_at"] {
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

fn one_task(properties: &str) -> (Db, Value) {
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
        "--properties",
        properties,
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
        "--properties",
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
            "properties": {"git_branch": "feature-1"},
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
            "properties": {"git_branch": "feature-1"},
        })
    );
}

#[test]
fn objects_have_exactly_the_contract_keys() {
    let (db, task) = one_task(r#"{"git_branch": "feature-1"}"#);

    assert_keys(&task, &TASK_KEYS);
    assert_eq!(task["properties"]["git_branch"], "feature-1");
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
    assert!(!db.dir.path().join("garage.db").exists());
}

#[tokio::test]
async fn any_command_creates_database_with_current_schema() {
    let commands: [&[&str]; 3] = [
        &["projects", "get"],
        &["tasks", "get"],
        &["projects", "add", "--directory", "."],
    ];

    for command in commands {
        let db = Db::new();
        let path = db.dir.path().join("garage.db");
        assert!(!path.exists());

        db.ok(command);

        assert!(path.exists(), "{command:?}");
        let pool = sqlx::SqlitePool::connect(&sqlite_url(&path)).await.unwrap();
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&pool)
            .await
            .unwrap();
        let objects: Vec<(String, String)> = sqlx::query_as(
            "SELECT type, name FROM sqlite_master
             WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let task_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('tasks') ORDER BY cid")
                .fetch_all(&pool)
                .await
                .unwrap();
        let project_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('projects') ORDER BY cid")
                .fetch_all(&pool)
                .await
                .unwrap();
        pool.close().await;

        assert_eq!(version, 4, "{command:?}");
        assert_eq!(
            objects,
            [
                ("index".to_owned(), "idx_tasks_project_id".to_owned()),
                ("table".to_owned(), "projects".to_owned()),
                ("table".to_owned(), "tasks".to_owned()),
            ],
            "{command:?}"
        );
        assert_eq!(project_columns, PROJECT_KEYS, "{command:?}");
        assert_eq!(task_columns, TASK_KEYS, "{command:?}");
    }
}

#[test]
fn reopening_database_keeps_projects_and_tasks() {
    let (db, _) = one_task(r#"{"branch": "main"}"#);
    db.ok(&["tasks", "add", "--project_id", "2", "--status", "ACTIVE"]);
    let projects = db.ok(&["projects", "get"]);
    let tasks = db.all_tasks();

    assert_eq!(db.ok(&["projects", "get"]), projects);
    assert_eq!(db.all_tasks(), tasks);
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
    assert!(!db.dir.path().join("garage.db").exists());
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
    assert!(!db.dir.path().join("garage.db").exists());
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
            "properties": null,
        })
    );
    assert_eq!(task["created_at"], task["updated_at"]);
    assert_eq!(task["next_process_at"], task["created_at"]);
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
fn add_task_with_invalid_properties_is_usage_error() {
    let db = two_projects();

    let stderr = db.fails(
        2,
        &["tasks", "add", "--project_id", "1", "--properties", "{bad"],
    );

    assert!(stderr.contains("--properties"), "{stderr}");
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
fn properties_round_trip_as_json_value() {
    let db = two_projects();

    for properties in [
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
            "--properties",
            &properties.to_string(),
        ]);
        assert_eq!(created["properties"], properties);
        assert_eq!(
            db.task(created["id"].as_i64().unwrap())["properties"],
            properties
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
    assert_eq!(updated["properties"], before["properties"]);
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
fn update_replaces_properties() {
    let (db, _) = one_task(r#"{"a": 1}"#);

    let updated = db.ok(&[
        "tasks",
        "update",
        "--id",
        "1",
        "--properties",
        r#"{"b": 2}"#,
    ]);

    assert_eq!(updated["properties"], json!({"b": 2}));
    assert_eq!(db.task(1)["properties"], json!({"b": 2}));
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
fn set_property_keeps_other_keys() {
    let (db, before) = one_task(r#"{"branch": "main"}"#);

    let updated = db.ok(&[
        "tasks",
        "set-property",
        "--id",
        "1",
        "--key",
        "prd_path",
        "/path/to/prd.md",
    ]);

    assert_keys(&updated, &TASK_KEYS);
    assert_eq!(
        updated["properties"],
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
fn set_property_overwrites_existing_key() {
    let (db, _) = one_task(r#"{"prd_path": "/old.md"}"#);

    let updated = db.ok(&[
        "tasks",
        "set-property",
        "--id",
        "1",
        "--key",
        "prd_path",
        "/new.md",
    ]);

    assert_eq!(updated["properties"], json!({"prd_path": "/new.md"}));
    assert_eq!(db.task(1), updated);
}

#[test]
fn set_property_creates_missing_properties() {
    let db = two_projects();
    db.ok(&["tasks", "add", "--project_id", "1"]);

    let updated = db.ok(&[
        "tasks",
        "set-property",
        "--id",
        "1",
        "--key",
        "prd_path",
        "/path/to/prd.md",
    ]);

    assert_eq!(
        updated["properties"],
        json!({"prd_path": "/path/to/prd.md"})
    );
    assert_eq!(db.task(1), updated);
}

#[test]
fn set_property_stores_value_as_string() {
    let (db, _) = one_task("{}");

    for value in ["42", "true", "null", r#"{"a": 1}"#, ""] {
        let updated = db.ok(&["tasks", "set-property", "--id", "1", "--key", "k", value]);

        assert_eq!(updated["properties"], json!({"k": value}), "{value:?}");
    }
}

#[test]
fn set_property_to_missing_task_fails() {
    let (db, before) = one_task("{}");

    let stderr = db.fails(
        1,
        &["tasks", "set-property", "--id", "999", "--key", "k", "v"],
    );

    assert!(stderr.contains("error: task 999 not found"), "{stderr}");
    assert_eq!(db.task(1), before);
}

#[test]
fn set_property_to_non_object_properties_fails() {
    let (db, before) = one_task("[1, 2]");

    let stderr = db.fails(
        1,
        &["tasks", "set-property", "--id", "1", "--key", "k", "v"],
    );

    assert!(
        stderr.contains("error: properties of task 1 are not a JSON object"),
        "{stderr}"
    );
    assert_eq!(db.task(1), before);
}

#[test]
fn set_property_without_id_key_or_value_is_usage_error() {
    let (db, before) = one_task("{}");
    let commands: [(&[&str], &str); 4] = [
        (&["tasks", "set-property", "--key", "k", "v"], "--id"),
        (&["tasks", "set-property", "--id", "1", "v"], "--key"),
        (
            &["tasks", "set-property", "--id", "1", "--key", "k"],
            "<VALUE>",
        ),
        (
            &["tasks", "set-property", "--id", "x", "--key", "k", "v"],
            "--id",
        ),
    ];

    for (command, missing) in commands {
        let stderr = db.fails(2, command);

        assert!(stderr.contains(missing), "{command:?}: {stderr}");
    }
    assert_eq!(db.task(1), before);
}

#[test]
fn metadata_option_is_gone() {
    let (db, before) = one_task("{}");

    for args in [
        &["tasks", "add", "--project_id", "1", "--metadata", "{}"][..],
        &["tasks", "update", "--id", "1", "--metadata", "{}"],
    ] {
        let stderr = db.fails(2, args);

        assert!(stderr.contains("unexpected argument"), "{args:?}: {stderr}");
    }
    assert_eq!(db.all_tasks(), json!([before]));
}

#[test]
fn add_property_command_is_gone() {
    let (db, before) = one_task(r#"{"a": 1}"#);

    let stderr = db.fails(
        2,
        &["tasks", "add-property", "--id", "1", "--key", "k", "v"],
    );

    assert!(stderr.contains("unrecognized subcommand"), "{stderr}");
    assert_eq!(db.task(1), before);
}

#[test]
fn add_task_with_properties() {
    let db = two_projects();

    let task = db.ok(&[
        "tasks",
        "add",
        "--project_id",
        "1",
        "--properties",
        r#"{"a": 1}"#,
    ]);

    assert_eq!(task["properties"], json!({"a": 1}));
    assert_eq!(db.properties(1), json!({"a": 1}));
}

#[test]
fn help_uses_properties_wording() {
    let db = Db::new();
    let commands: [&[&str]; 3] = [
        &["tasks", "add", "--help"],
        &["tasks", "update", "--help"],
        &["tasks", "set-property", "--help"],
    ];

    for command in commands {
        let output = run_cli(db.dir.path(), &[], command);
        let help = support::stdout(&output);

        assert_eq!(output.status.code(), Some(0), "{command:?}");
        assert!(help.contains("propert"), "{command:?}: {help}");
        assert!(
            !help.to_lowercase().contains("metadata"),
            "{command:?}: {help}"
        );
    }
}

#[test]
fn set_property_with_dotted_key_sets_nested_value() {
    let (db, before) = one_task(r#"{"specs": {"author": "me"}}"#);

    let updated = db.set_property("specs.proposal_path", "./proposals/1.md");

    assert_keys(&updated, &TASK_KEYS);
    assert_eq!(
        updated["properties"],
        json!({"specs": {"author": "me", "proposal_path": "./proposals/1.md"}})
    );
    assert_eq!(updated["name"], before["name"]);
    assert_eq!(updated["status"], before["status"]);
    assert_eq!(db.task(1), updated);
}

#[test]
fn set_property_creates_missing_nested_objects() {
    let (db, _) = one_task(r#"{"x": 1}"#);

    let updated = db.set_property("a.b.c", "v");

    assert_eq!(
        updated["properties"],
        json!({"x": 1, "a": {"b": {"c": "v"}}})
    );
    assert_eq!(db.properties(1), updated["properties"]);
}

#[test]
fn set_property_creates_nested_objects_without_properties() {
    let db = two_projects();
    db.ok(&["tasks", "add", "--project_id", "1"]);

    let updated = db.set_property("specs.path", "p.md");

    assert_eq!(updated["properties"], json!({"specs": {"path": "p.md"}}));
}

#[test]
fn set_property_replaces_existing_nested_value() {
    let (db, _) = one_task(r#"{"specs": {"path": "old"}}"#);

    let updated = db.set_property("specs.path", "new");

    assert_eq!(updated["properties"], json!({"specs": {"path": "new"}}));
    assert_eq!(db.properties(1), json!({"specs": {"path": "new"}}));
}

#[test]
fn set_property_replaces_an_existing_object() {
    let (db, _) = one_task(r#"{"specs": {"path": {"deep": 1}}}"#);

    let updated = db.set_property("specs", "flat");

    assert_eq!(updated["properties"], json!({"specs": "flat"}));
}

#[test]
fn set_property_through_a_non_object_fails_and_keeps_task() {
    let (db, before) = one_task(r#"{"specs": "x"}"#);
    thread::sleep(Duration::from_millis(1100));

    let stderr = db.fails(
        1,
        &[
            "tasks",
            "set-property",
            "--id",
            "1",
            "--key",
            "specs.proposal_path",
            "v",
        ],
    );

    assert!(
        stderr.contains("error: property 'specs' of task 1 is not a JSON object"),
        "{stderr}"
    );
    let after = db.task(1);
    assert_eq!(after, before);
    assert_eq!(after["updated_at"], before["updated_at"]);
}

#[test]
fn set_property_with_empty_key_part_is_usage_error() {
    let (db, before) = one_task(r#"{"specs": {"path": "p"}}"#);

    for key in ["specs.", ".specs", "specs..path", ""] {
        let stderr = db.fails(
            2,
            &["tasks", "set-property", "--id", "1", "--key", key, "v"],
        );

        assert!(stderr.contains("--key"), "{key:?}: {stderr}");
        assert!(stderr.contains("must be non-empty"), "{key:?}: {stderr}");
    }
    assert_eq!(db.task(1), before);
}

#[test]
fn set_property_with_reserved_garage_key_fails() {
    let (db, before) = one_task(r#"{"a": 1}"#);

    for key in ["garage", "garage.key"] {
        let stderr = db.fails(
            1,
            &["tasks", "set-property", "--id", "1", "--key", key, "v"],
        );

        assert!(
            stderr.contains("error: property 'garage' is reserved for Garage"),
            "{key}: {stderr}"
        );
    }
    assert_eq!(db.task(1), before);
}

const INVALID_GIT_PROPERTIES: [(&str, &str); 7] = [
    (
        r#"{"git": "x"}"#,
        r#"invalid 'git': expected an object, got "x""#,
    ),
    (
        r#"{"git": null}"#,
        "invalid 'git': expected an object, got null",
    ),
    (
        r#"{"git": {"branch": "main"}}"#,
        "invalid 'git.branch': 'git' may hold only 'target_worktree'",
    ),
    (
        r#"{"git": {"target_worktree": ""}}"#,
        r#"invalid 'git.target_worktree': expected a non-blank string, got """#,
    ),
    (
        r#"{"git": {"target_worktree": "  "}}"#,
        r#"invalid 'git.target_worktree': expected a non-blank string, got "  ""#,
    ),
    (
        r#"{"git": {"target_worktree": null}}"#,
        "invalid 'git.target_worktree': expected a non-blank string, got null",
    ),
    (
        r#"{"git": {"target_worktree": 1}}"#,
        "invalid 'git.target_worktree': expected a non-blank string, got 1",
    ),
];

fn target_worktree(task: &Value) -> Value {
    task["properties"]["git"]["target_worktree"].clone()
}

#[test]
fn add_task_with_an_invalid_git_property_fails() {
    let db = two_projects();

    for (properties, error) in INVALID_GIT_PROPERTIES {
        let stderr = db.fails(
            1,
            &[
                "tasks",
                "add",
                "--project_id",
                "1",
                "--properties",
                properties,
            ],
        );

        assert!(
            stderr.contains(&format!("error: {error}")),
            "{properties}: {stderr}"
        );
    }
    assert_eq!(db.all_tasks(), json!([]));
}

#[test]
fn update_task_with_an_invalid_git_property_fails() {
    let (db, before) = one_task(r#"{"a": 1}"#);

    for (properties, error) in INVALID_GIT_PROPERTIES {
        let stderr = db.fails(
            1,
            &[
                "tasks",
                "update",
                "--id",
                "1",
                "--project_id",
                "2",
                "--properties",
                properties,
            ],
        );

        assert!(
            stderr.contains(&format!("error: {error}")),
            "{properties}: {stderr}"
        );
    }
    assert_eq!(db.task(1), before);
}

#[test]
fn add_task_with_an_empty_git_object_is_accepted() {
    let db = two_projects();

    let created = db.ok(&[
        "tasks",
        "add",
        "--project_id",
        "1",
        "--properties",
        r#"{"git": {}}"#,
    ]);

    assert_eq!(created["properties"], json!({"git": {}}));
}

#[test]
fn set_property_with_an_invalid_git_key_or_value_fails() {
    let (db, before) = one_task(r#"{"a": 1}"#);

    for (key, value, error) in [
        ("git", "x", r#"invalid 'git': expected an object, got "x""#),
        (
            "git.branch",
            "main",
            "invalid 'git.branch': 'git' may hold only 'target_worktree'",
        ),
        (
            "git.target_worktree.x",
            "y",
            "invalid 'git.target_worktree.x': 'git' may hold only 'target_worktree'",
        ),
        (
            "git.target_worktree",
            "",
            r#"invalid 'git.target_worktree': expected a non-blank string, got """#,
        ),
        (
            "git.target_worktree",
            " ",
            r#"invalid 'git.target_worktree': expected a non-blank string, got " ""#,
        ),
    ] {
        let stderr = db.fails(
            1,
            &["tasks", "set-property", "--id", "1", "--key", key, value],
        );

        assert!(
            stderr.contains(&format!("error: {error}")),
            "{key}: {stderr}"
        );
    }
    let after = db.task(1);
    assert_eq!(after, before);
    assert_eq!(after["updated_at"], before["updated_at"]);
}

#[test]
fn relative_target_worktree_is_stored_resolved_against_the_project() {
    let db = two_projects();
    let alpha = db.subdir("alpha");
    let root = alpha.strip_suffix("/alpha").unwrap();

    let created = db.ok(&[
        "tasks",
        "add",
        "--project_id",
        "1",
        "--properties",
        r#"{"git": {"target_worktree": "../wt"}, "dir": "../x"}"#,
    ]);

    let expected = json!(format!("{root}/wt"));
    assert_eq!(target_worktree(&created), expected);
    assert_eq!(created["properties"]["dir"], json!("../x"));
    assert_eq!(target_worktree(&db.task(1)), expected);
}

#[test]
fn set_property_resolves_the_target_worktree() {
    let (db, _) = one_task(r#"{"a": 1}"#);
    let alpha = db.subdir("alpha");

    let updated = db.set_property("git.target_worktree", "./.claude/worktrees/feat-x/");

    assert_eq!(
        updated["properties"],
        json!({"a": 1, "git": {"target_worktree": format!("{alpha}/.claude/worktrees/feat-x")}})
    );
    assert_eq!(db.task(1), updated);
}

#[test]
fn update_resolves_the_target_worktree_against_the_task_project() {
    let (db, _) = one_task(r#"{"a": 1}"#);
    let alpha = db.subdir("alpha");
    let beta = db.subdir("beta");

    let same = db.ok(&[
        "tasks",
        "update",
        "--id",
        "1",
        "--properties",
        r#"{"git": {"target_worktree": "wt"}}"#,
    ]);
    assert_eq!(target_worktree(&same), json!(format!("{alpha}/wt")));

    let moved = db.ok(&[
        "tasks",
        "update",
        "--id",
        "1",
        "--project_id",
        "2",
        "--properties",
        r#"{"git": {"target_worktree": "wt"}}"#,
    ]);
    assert_eq!(moved["project_id"], json!(2));
    assert_eq!(target_worktree(&moved), json!(format!("{beta}/wt")));

    let only_moved = db.ok(&["tasks", "update", "--id", "1", "--project_id", "1"]);
    assert_eq!(only_moved["project_id"], json!(1));
    assert_eq!(target_worktree(&only_moved), json!(format!("{beta}/wt")));
}

#[test]
fn target_worktree_is_normalised_on_every_save() {
    let (db, _) = one_task(r#"{"a": 1}"#);
    let alpha = db.subdir("alpha");
    let cases = [
        ("/work//wt/./a/../b/", "/work/wt/b".to_owned()),
        ("/work/wt", "/work/wt".to_owned()),
        ("~/wt", format!("{alpha}/~/wt")),
    ];

    for (value, stored) in &cases {
        let properties = json!({"git": {"target_worktree": value}}).to_string();
        let added = db.ok(&[
            "tasks",
            "add",
            "--project_id",
            "1",
            "--properties",
            &properties,
        ]);
        let updated = db.ok(&["tasks", "update", "--id", "1", "--properties", &properties]);
        let set = db.set_property("git.target_worktree", value);

        for task in [&added, &updated, &set] {
            assert_eq!(target_worktree(task), json!(stored), "{value}: {task}");
        }
    }
}

#[tokio::test]
async fn set_property_keeps_legacy_keys_under_git() {
    let db = Db::new();
    db.store_legacy_tasks(&[json!({"git": {"branch": "main"}})])
        .await;

    let updated = db.set_property("git.target_worktree", "/work/wt");

    assert_eq!(
        updated["properties"],
        json!({"git": {"branch": "main", "target_worktree": "/work/wt"}})
    );
}

#[test]
fn add_task_with_reserved_garage_property_fails() {
    let db = two_projects();

    let stderr = db.fails(
        1,
        &[
            "tasks",
            "add",
            "--project_id",
            "1",
            "--properties",
            r#"{"garage": {"task_id": 5}}"#,
        ],
    );

    assert!(
        stderr.contains("error: property 'garage' is reserved for Garage"),
        "{stderr}"
    );
    assert_eq!(db.all_tasks(), json!([]));
}

#[test]
fn update_task_with_reserved_garage_property_fails() {
    let (db, before) = one_task(r#"{"a": 1}"#);

    let stderr = db.fails(
        1,
        &[
            "tasks",
            "update",
            "--id",
            "1",
            "--properties",
            r#"{"garage": 1}"#,
        ],
    );

    assert!(
        stderr.contains("error: property 'garage' is reserved for Garage"),
        "{stderr}"
    );
    assert_eq!(db.task(1), before);
}

#[test]
fn nested_garage_key_in_properties_is_accepted() {
    let db = two_projects();

    let created = db.ok(&[
        "tasks",
        "add",
        "--project_id",
        "1",
        "--properties",
        r#"{"a": {"garage": 1}}"#,
    ]);
    let updated = db.ok(&[
        "tasks",
        "update",
        "--id",
        "1",
        "--properties",
        r#"{"b": {"garage": 2}}"#,
    ]);

    assert_eq!(created["properties"], json!({"a": {"garage": 1}}));
    assert_eq!(updated["properties"], json!({"b": {"garage": 2}}));
}

#[tokio::test]
async fn legacy_properties_are_shown_as_stored() {
    let db = Db::new();
    db.store_legacy_tasks(&[
        json!({"garage": {"task_id": 99}}),
        json!({"specs.proposal_path": "old"}),
    ])
    .await;

    let first = db.task(1);
    let second = db.task(2);

    assert_keys(&first, &TASK_KEYS);
    assert_eq!(first["properties"], json!({"garage": {"task_id": 99}}));
    assert_eq!(second["properties"], json!({"specs.proposal_path": "old"}));
}

#[tokio::test]
async fn edits_keep_next_process_at_of_a_postponed_task() {
    let (db, _) = one_task(r#"{"branch": "main"}"#);
    let later = Utc::now() + TimeDelta::seconds(300);
    let config = StorageConfig {
        url: sqlite_url(&db.dir.path().join("garage.db")),
        ..StorageConfig::default()
    };
    let storage = Storage::connect(&config).await.unwrap();
    storage.postpone_task(1, later).await.unwrap();
    storage.close().await;
    let postponed = db.task(1);
    assert_eq!(postponed["next_process_at"], later.timestamp());

    let edits: [&[&str]; 6] = [
        &["tasks", "update", "--id", "1", "--status", "DRAFT"],
        &["tasks", "update", "--id", "1", "--status", "ACTIVE"],
        &["tasks", "update", "--id", "1", "--target_step", "s2"],
        &[
            "tasks",
            "update",
            "--id",
            "1",
            "--properties",
            r#"{"b": 1}"#,
        ],
        &[
            "tasks",
            "update",
            "--id",
            "1",
            "--passed_steps",
            r#"["s1"]"#,
        ],
        &["tasks", "set-property", "--id", "1", "--key", "c", "v"],
    ];
    for edit in edits {
        let edited = db.ok(edit);

        assert_eq!(edited["next_process_at"], later.timestamp(), "{edit:?}");
        assert_eq!(db.task(1), edited, "{edit:?}");
    }
}

#[tokio::test]
async fn set_property_keeps_legacy_garage_key() {
    let db = Db::new();
    db.store_legacy_tasks(&[json!({"garage": {"task_id": 99}})])
        .await;

    let updated = db.set_property("a", "v");

    assert_eq!(
        updated["properties"],
        json!({"garage": {"task_id": 99}, "a": "v"})
    );
}

#[tokio::test]
async fn set_property_keeps_legacy_flat_dotted_key() {
    let db = Db::new();
    db.store_legacy_tasks(&[json!({"specs.proposal_path": "old"})])
        .await;

    let updated = db.set_property("specs.proposal_path", "new");

    assert_eq!(
        updated["properties"],
        json!({"specs.proposal_path": "old", "specs": {"proposal_path": "new"}})
    );
}

const INVALID_EXECUTOR_PROPERTIES: [(&str, &str); 7] = [
    (
        r#"{"model": "x"}"#,
        "'model' is no longer supported, use 'claude.model'",
    ),
    (
        r#"{"effort": "high"}"#,
        "'effort' is no longer supported, use 'claude.effort'",
    ),
    (
        r#"{"claude": {"sandbox": "x"}}"#,
        "invalid 'claude.sandbox': 'claude' may hold only 'model' and 'effort'",
    ),
    (
        r#"{"codex": "m1"}"#,
        r#"invalid 'codex': expected an object, got "m1""#,
    ),
    (
        r#"{"claude": {"model": ""}}"#,
        r#"invalid 'claude.model': expected a non-blank string, got """#,
    ),
    (
        r#"{"codex": {"effort": 3}}"#,
        "invalid 'codex.effort': expected a non-blank string, got 3",
    ),
    (
        r#"{"claude": null}"#,
        "invalid 'claude': expected an object, got null",
    ),
];

#[test]
fn add_and_update_task_with_executor_settings_store_them() {
    let (db, _) = one_task(r#"{"a": 1}"#);

    let created = db.ok(&[
        "tasks",
        "add",
        "--project_id",
        "1",
        "--properties",
        r#"{"claude": {"model": "t1", "effort": "turbo"}, "codex": {}, "review": {"codex": {"model": ""}}}"#,
    ]);
    let updated = db.ok(&[
        "tasks",
        "update",
        "--id",
        "1",
        "--properties",
        r#"{"codex": {"effort": "minimal"}}"#,
    ]);

    assert_eq!(
        created["properties"],
        json!({"claude": {"model": "t1", "effort": "turbo"}, "codex": {}, "review": {"codex": {"model": ""}}})
    );
    assert_eq!(
        updated["properties"],
        json!({"codex": {"effort": "minimal"}})
    );
}

#[test]
fn add_task_with_invalid_executor_settings_or_flat_keys_fails() {
    let db = two_projects();

    for (properties, error) in INVALID_EXECUTOR_PROPERTIES {
        let stderr = db.fails(
            1,
            &[
                "tasks",
                "add",
                "--project_id",
                "1",
                "--properties",
                properties,
            ],
        );

        assert!(
            stderr.contains(&format!("error: {error}")),
            "{properties}: {stderr}"
        );
    }
    assert_eq!(db.all_tasks(), json!([]));
}

#[test]
fn update_task_with_invalid_executor_settings_or_flat_keys_fails() {
    let (db, before) = one_task(r#"{"a": 1}"#);

    for (properties, error) in INVALID_EXECUTOR_PROPERTIES {
        let stderr = db.fails(
            1,
            &["tasks", "update", "--id", "1", "--properties", properties],
        );

        assert!(
            stderr.contains(&format!("error: {error}")),
            "{properties}: {stderr}"
        );
    }
    assert_eq!(db.task(1), before);
}

#[test]
fn set_property_writes_executor_settings_keeping_other_properties() {
    let (db, _) = one_task(r#"{"a": 1, "claude": {"effort": "high"}}"#);

    let model = db.ok(&[
        "tasks",
        "set-property",
        "--id",
        "1",
        "--key",
        "claude.model",
        "claude-opus-5-5",
    ]);
    let codex = db.ok(&[
        "tasks",
        "set-property",
        "--id",
        "1",
        "--key",
        "codex.effort",
        "minimal",
    ]);

    assert_eq!(
        model["properties"],
        json!({"a": 1, "claude": {"effort": "high", "model": "claude-opus-5-5"}})
    );
    assert_eq!(
        codex["properties"],
        json!({"a": 1, "claude": {"effort": "high", "model": "claude-opus-5-5"}, "codex": {"effort": "minimal"}})
    );
}

#[test]
fn set_property_with_an_invalid_executor_key_or_value_fails() {
    let (db, before) = one_task(r#"{"a": 1}"#);

    for (key, value, error) in [
        (
            "claude",
            "x",
            r#"invalid 'claude': expected an object, got "x""#,
        ),
        (
            "claude.sandbox",
            "x",
            "invalid 'claude.sandbox': 'claude' may hold only 'model' and 'effort'",
        ),
        (
            "codex.model.x",
            "y",
            "invalid 'codex.model.x': 'codex' may hold only 'model' and 'effort'",
        ),
        (
            "model",
            "x",
            "'model' is no longer supported, use 'claude.model'",
        ),
        (
            "effort",
            "high",
            "'effort' is no longer supported, use 'claude.effort'",
        ),
        (
            "codex.effort",
            " ",
            r#"invalid 'codex.effort': expected a non-blank string, got " ""#,
        ),
    ] {
        let stderr = db.fails(
            1,
            &["tasks", "set-property", "--id", "1", "--key", key, value],
        );

        assert!(
            stderr.contains(&format!("error: {error}")),
            "{key}: {stderr}"
        );
    }
    let after = db.task(1);
    assert_eq!(after, before);
    assert_eq!(after["updated_at"], before["updated_at"]);
}
