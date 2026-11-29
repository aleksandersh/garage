use chrono::{DateTime, TimeDelta, Utc};
use garage_common::{
    NewProject, NewTask, Project, ProjectFilter, StorageConfig, Task, TaskFilter, TaskProperty,
    TaskStatus, TaskUpdate,
};
use garage_storage::{SaveStepResult, StepResultUpdate, Storage, StorageError};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tempfile::TempDir;

struct Fixture {
    storage: Storage,
    config: StorageConfig,
    _dir: TempDir,
}

async fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    let config = StorageConfig {
        url: format!("sqlite://{}", dir.path().join("test.db").display()),
        ..StorageConfig::default()
    };
    let storage = Storage::connect(&config).await.unwrap();
    Fixture {
        storage,
        config,
        _dir: dir,
    }
}

fn assert_recent(at: DateTime<Utc>) {
    assert!((Utc::now() - at).num_seconds().abs() <= 5, "{at}");
    assert_eq!(at.timestamp_subsec_nanos(), 0, "{at}");
}

fn project(directory: &str) -> NewProject {
    NewProject {
        name: None,
        directory: directory.to_owned(),
    }
}

fn named(name: &str) -> NewProject {
    NewProject {
        name: Some(name.to_owned()),
        directory: "/work/test".to_owned(),
    }
}

fn new_task(project_id: i64) -> NewTask {
    NewTask {
        project_id,
        ..NewTask::default()
    }
}

fn update(id: i64) -> TaskUpdate {
    TaskUpdate {
        id,
        ..TaskUpdate::default()
    }
}

fn property(task_id: i64, key: &str, value: Value) -> TaskProperty {
    TaskProperty {
        task_id,
        key: key.parse().unwrap(),
        value,
    }
}

async fn all_tasks(storage: &Storage) -> Vec<Task> {
    storage.get_tasks(TaskFilter::default()).await.unwrap()
}

async fn task(storage: &Storage, id: i64) -> Task {
    storage.get_task(id).await.unwrap()
}

fn ids(tasks: &[Task]) -> Vec<i64> {
    tasks.iter().map(|task| task.id).collect()
}

#[tokio::test]
async fn reconnecting_keeps_existing_rows() {
    let Fixture {
        storage,
        config,
        _dir,
    } = fixture().await;
    let project = storage.create_project(named("Alpha")).await.unwrap();
    storage.create_task(new_task(project.id)).await.unwrap();
    let before = all_tasks(&storage).await;
    storage.close().await;

    let storage = Storage::connect(&config).await.unwrap();
    assert_eq!(all_tasks(&storage).await, before);
}

#[tokio::test]
async fn connect_to_missing_directory_reports_url() {
    let dir = TempDir::new().unwrap();
    let url = format!(
        "sqlite://{}",
        dir.path().join("missing").join("x.db").display()
    );
    let config = StorageConfig {
        url: url.clone(),
        ..StorageConfig::default()
    };

    let err = Storage::connect(&config).await.err().unwrap();
    assert!(matches!(err, StorageError::Open { .. }), "{err:?}");
    assert!(err.to_string().contains(&url), "{err}");
}

#[tokio::test]
async fn connect_sets_schema_version() {
    let f = fixture().await;
    let version = f.storage.schema_version().await.unwrap();
    assert_eq!(version, 4);
}

#[tokio::test]
async fn connect_enables_wal_mode() {
    let f = fixture().await;
    let pool = SqlitePool::connect(&f.config.url).await.unwrap();
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(mode, "wal");
    pool.close().await;
}

#[tokio::test]
async fn connect_migrates_old_projects_table_with_directory() {
    let dir = TempDir::new().unwrap();
    let config = StorageConfig {
        url: format!("sqlite://{}", dir.path().join("old.db").display()),
        ..StorageConfig::default()
    };
    let pool = SqlitePool::connect(&format!("{}?mode=rwc", config.url))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE projects (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT,
            created_at INTEGER NOT NULL
        )",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO projects (name, created_at) VALUES ('Old', 1700000000)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE projects ADD COLUMN directory TEXT")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE projects SET directory = '/work/old' WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let storage = Storage::connect(&config).await.unwrap();
    storage
        .create_project(NewProject {
            name: Some("New".to_owned()),
            directory: "/work/new".to_owned(),
        })
        .await
        .unwrap();
    storage.close().await;
    let storage = Storage::connect(&config).await.unwrap();

    let projects = storage
        .get_projects(ProjectFilter::default())
        .await
        .unwrap();
    let names_and_directories: Vec<_> = projects
        .iter()
        .map(|project| (project.name.as_deref(), project.directory.as_str()))
        .collect();
    assert_eq!(
        names_and_directories,
        [(Some("Old"), "/work/old"), (Some("New"), "/work/new")]
    );
}

#[tokio::test]
async fn connect_renames_stage_to_target_step_in_old_tasks_table() {
    let dir = TempDir::new().unwrap();
    let config = StorageConfig {
        url: format!("sqlite://{}", dir.path().join("old.db").display()),
        ..StorageConfig::default()
    };
    let pool = SqlitePool::connect(&format!("{}?mode=rwc", config.url))
        .await
        .unwrap();
    for statement in [
        "CREATE TABLE projects (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT,
            directory TEXT,
            created_at INTEGER NOT NULL
        )",
        "CREATE TABLE tasks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects(id),
            name TEXT,
            status TEXT NOT NULL,
            stage TEXT,
            metadata JSONB,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        )",
        "INSERT INTO projects (name, directory, created_at) VALUES ('Old', '/work/old', 1700000000)",
        "INSERT INTO tasks (project_id, name, status, stage, created_at, updated_at)
         VALUES (1, 'Old task', 'ACTIVE', 'review', 1700000000, 1700000000)",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    pool.close().await;

    let storage = Storage::connect(&config).await.unwrap();
    storage.close().await;
    let storage = Storage::connect(&config).await.unwrap();

    let old = task(&storage, 1).await;
    assert_eq!(old.target_step.as_deref(), Some("review"));
    assert!(old.passed_steps.is_empty(), "{:?}", old.passed_steps);
    let created = storage
        .create_task(NewTask {
            target_step: Some("plan".to_owned()),
            ..new_task(1)
        })
        .await
        .unwrap();
    let updated = storage
        .update_task(TaskUpdate {
            target_step: Some("implement".to_owned()),
            ..update(created.id)
        })
        .await
        .unwrap();
    assert_eq!(updated.target_step.as_deref(), Some("implement"));
    assert_eq!(task(&storage, created.id).await, updated);
}

#[tokio::test]
async fn connect_renames_step_to_target_step_and_adds_passed_steps() {
    let dir = TempDir::new().unwrap();
    let config = StorageConfig {
        url: format!("sqlite://{}", dir.path().join("old.db").display()),
        ..StorageConfig::default()
    };
    let pool = SqlitePool::connect(&format!("{}?mode=rwc", config.url))
        .await
        .unwrap();
    for statement in [
        "CREATE TABLE projects (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT,
            directory TEXT,
            created_at INTEGER NOT NULL
        )",
        "CREATE TABLE tasks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects(id),
            name TEXT,
            status TEXT NOT NULL,
            step TEXT,
            metadata JSONB,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        )",
        "INSERT INTO projects (name, directory, created_at) VALUES ('Old', '/work/old', 1700000000)",
        "INSERT INTO tasks (project_id, name, status, step, metadata, created_at, updated_at)
         VALUES (1, 'Old task', 'ACTIVE', 'write_code', jsonb('{\"k\": 1}'), 1700000000, 1700000000)",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    pool.close().await;

    let storage = Storage::connect(&config).await.unwrap();
    storage.close().await;
    let storage = Storage::connect(&config).await.unwrap();

    let old = task(&storage, 1).await;
    assert_eq!(old.target_step.as_deref(), Some("write_code"));
    assert!(old.passed_steps.is_empty(), "{:?}", old.passed_steps);
    assert_eq!(old.properties, Some(json!({"k": 1})));
    let updated = storage
        .update_task(TaskUpdate {
            passed_steps: Some(vec!["create_worktree".to_owned()]),
            ..update(1)
        })
        .await
        .unwrap();
    assert_eq!(updated.passed_steps, ["create_worktree"]);
    assert_eq!(updated.target_step.as_deref(), Some("write_code"));
    assert_eq!(task(&storage, 1).await, updated);
}

#[tokio::test]
async fn connect_renames_metadata_to_properties_keeping_values() {
    let dir = TempDir::new().unwrap();
    let config = StorageConfig {
        url: format!("sqlite://{}", dir.path().join("old.db").display()),
        ..StorageConfig::default()
    };
    let pool = SqlitePool::connect(&format!("{}?mode=rwc", config.url))
        .await
        .unwrap();
    for statement in [
        "CREATE TABLE projects (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT,
            directory TEXT NOT NULL,
            created_at INTEGER NOT NULL
        )",
        "CREATE TABLE tasks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects(id),
            name TEXT,
            status TEXT NOT NULL,
            target_step TEXT,
            passed_steps JSONB,
            metadata JSONB,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        )",
        "INSERT INTO projects (name, directory, created_at) VALUES ('Old', '/work/old', 1700000000)",
        "INSERT INTO tasks (project_id, status, passed_steps, metadata, created_at, updated_at)
         VALUES (1, 'ACTIVE', jsonb('[]'), jsonb('{\"a\": 1}'), 1700000000, 1700000000)",
        "INSERT INTO tasks (project_id, status, passed_steps, metadata, created_at, updated_at)
         VALUES (1, 'DRAFT', jsonb('[]'), jsonb('{\"garage\": {\"task_id\": 99}, \"specs.path\": \"old\"}'), 1700000000, 1700000000)",
        "INSERT INTO tasks (project_id, status, passed_steps, created_at, updated_at)
         VALUES (1, 'DRAFT', jsonb('[]'), 1700000000, 1700000000)",
        "PRAGMA user_version = 2",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    pool.close().await;

    let storage = Storage::connect(&config).await.unwrap();
    storage.close().await;
    let storage = Storage::connect(&config).await.unwrap();

    assert_eq!(storage.schema_version().await.unwrap(), 4);
    let tasks = all_tasks(&storage).await;
    assert_eq!(ids(&tasks), [1, 2, 3]);
    assert_eq!(tasks[0].properties, Some(json!({"a": 1})));
    assert_eq!(
        tasks[1].properties,
        Some(json!({"garage": {"task_id": 99}, "specs.path": "old"}))
    );
    assert_eq!(tasks[2].properties, None);
    let pool = SqlitePool::connect(&config.url).await.unwrap();
    let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('tasks')")
        .fetch_all(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert!(
        columns.iter().any(|column| column == "properties"),
        "{columns:?}"
    );
    assert!(
        !columns.iter().any(|column| column == "metadata"),
        "{columns:?}"
    );
}

#[tokio::test]
async fn create_project_with_name() {
    let f = fixture().await;
    let project = f.storage.create_project(named("Alpha")).await.unwrap();

    assert_eq!(project.id, 1);
    assert_eq!(project.name.as_deref(), Some("Alpha"));
    assert_eq!(project.directory, "/work/test");
    assert_recent(project.created_at);
}

#[tokio::test]
async fn create_project_with_directory() {
    let f = fixture().await;

    let created = f
        .storage
        .create_project(NewProject {
            directory: "/work/alpha".to_owned(),
            ..named("Alpha")
        })
        .await
        .unwrap();

    assert_eq!(created.directory, "/work/alpha");
    assert_eq!(
        f.storage
            .get_projects(ProjectFilter::default())
            .await
            .unwrap(),
        [created]
    );
}

#[tokio::test]
async fn create_project_without_name() {
    let f = fixture().await;
    let p = f
        .storage
        .create_project(project("/work/unnamed"))
        .await
        .unwrap();
    assert_eq!(p.name, None);
    assert_eq!(p.directory, "/work/unnamed");
}

async fn two_projects() -> (Fixture, [Project; 2]) {
    let f = fixture().await;
    let alpha = f.storage.create_project(named("Alpha")).await.unwrap();
    let unnamed = f
        .storage
        .create_project(project("/work/unnamed"))
        .await
        .unwrap();
    (f, [alpha, unnamed])
}

#[tokio::test]
async fn get_projects_without_filter_returns_all_in_id_order() {
    let (f, created) = two_projects().await;

    let projects = f
        .storage
        .get_projects(ProjectFilter::default())
        .await
        .unwrap();

    assert_eq!(projects, created);
}

#[tokio::test]
async fn get_projects_by_id() {
    let (f, [_, unnamed]) = two_projects().await;

    let projects = f
        .storage
        .get_projects(ProjectFilter { id: Some(2) })
        .await
        .unwrap();

    assert_eq!(projects, [unnamed]);
}

#[tokio::test]
async fn get_missing_project_returns_empty() {
    let (f, _) = two_projects().await;

    let projects = f
        .storage
        .get_projects(ProjectFilter { id: Some(42) })
        .await
        .unwrap();

    assert!(projects.is_empty(), "{projects:?}");
}

#[tokio::test]
async fn get_projects_from_empty_database_returns_empty() {
    let f = fixture().await;

    let projects = f
        .storage
        .get_projects(ProjectFilter::default())
        .await
        .unwrap();

    assert!(projects.is_empty(), "{projects:?}");
}

#[tokio::test]
async fn get_project_by_id() {
    let f = fixture().await;
    let created = f.storage.create_project(named("Alpha")).await.unwrap();

    let project = f.storage.get_project(1).await.unwrap();

    assert_eq!(project, created);
}

#[tokio::test]
async fn get_missing_project_fails_with_not_found() {
    let f = fixture().await;

    let err = f.storage.get_project(42).await.unwrap_err();

    assert!(matches!(err, StorageError::ProjectNotFound(42)), "{err:?}");
}

#[tokio::test]
async fn create_task_with_defaults() {
    let f = fixture().await;
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();

    let created = f.storage.create_task(new_task(1)).await.unwrap();

    assert_eq!(created.id, 1);
    assert_eq!(created.project_id, 1);
    assert_eq!(created.status, TaskStatus::Draft);
    assert_eq!(created.name, None);
    assert_eq!(created.target_step, None);
    assert!(
        created.passed_steps.is_empty(),
        "{:?}",
        created.passed_steps
    );
    assert_eq!(created.properties, None);
    assert_eq!(created.created_at, created.updated_at);
    assert_eq!(created.next_process_at, created.created_at);
    assert_recent(created.created_at);
    assert_eq!(task(&f.storage, 1).await, created);
}

#[tokio::test]
async fn create_task_with_all_fields() {
    let f = fixture().await;
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();

    let created = f
        .storage
        .create_task(NewTask {
            project_id: 1,
            name: Some("Write docs".to_owned()),
            target_step: Some("review".to_owned()),
            status: Some(TaskStatus::Active),
            properties: Some(json!({"k": 1})),
        })
        .await
        .unwrap();

    let stored = task(&f.storage, created.id).await;
    assert_eq!(stored, created);
    assert_eq!(stored.name.as_deref(), Some("Write docs"));
    assert_eq!(stored.status, TaskStatus::Active);
    assert_eq!(stored.target_step.as_deref(), Some("review"));
    assert_eq!(stored.properties, Some(json!({"k": 1})));
}

#[tokio::test]
async fn properties_round_trip() {
    let f = fixture().await;
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();

    for properties in [
        json!({}),
        json!({"k": 1}),
        json!(123),
        json!("text"),
        json!([1, "two", null]),
        json!({"nested": {"a": [true, 1.5]}}),
        Value::Null,
    ] {
        let created = f
            .storage
            .create_task(NewTask {
                properties: Some(properties.clone()),
                ..new_task(1)
            })
            .await
            .unwrap();
        assert_eq!(
            task(&f.storage, created.id).await.properties,
            Some(properties)
        );
    }
}

#[tokio::test]
async fn create_task_for_missing_project_fails() {
    let f = fixture().await;
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();

    let err = f.storage.create_task(new_task(999)).await.unwrap_err();

    assert!(matches!(err, StorageError::ProjectNotFound(999)), "{err:?}");
    assert!(
        all_tasks(&f.storage).await.is_empty(),
        "{:?}",
        all_tasks(&f.storage).await
    );
}

async fn three_tasks() -> Fixture {
    let f = fixture().await;
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();
    for project_id in [1, 1, 2] {
        f.storage.create_task(new_task(project_id)).await.unwrap();
    }
    f
}

#[tokio::test]
async fn get_tasks_without_filters_returns_all_in_id_order() {
    let f = three_tasks().await;
    assert_eq!(ids(&all_tasks(&f.storage).await), [1, 2, 3]);
}

#[tokio::test]
async fn get_tasks_by_project() {
    let f = three_tasks().await;
    let filter = TaskFilter {
        project_id: Some(1),
        ..TaskFilter::default()
    };
    assert_eq!(ids(&f.storage.get_tasks(filter).await.unwrap()), [1, 2]);
}

#[tokio::test]
async fn get_tasks_by_id() {
    let f = three_tasks().await;
    let filter = TaskFilter {
        id: Some(3),
        ..TaskFilter::default()
    };
    assert_eq!(ids(&f.storage.get_tasks(filter).await.unwrap()), [3]);
}

#[tokio::test]
async fn get_tasks_by_status() {
    let f = three_tasks().await;
    for id in [1, 3] {
        f.storage
            .update_task(TaskUpdate {
                status: Some(TaskStatus::Active),
                ..update(id)
            })
            .await
            .unwrap();
    }

    for (status, expected) in [
        (TaskStatus::Active, &[1, 3][..]),
        (TaskStatus::Draft, &[2]),
        (TaskStatus::Finished, &[]),
    ] {
        let filter = TaskFilter {
            status: Some(status),
            ..TaskFilter::default()
        };
        assert_eq!(
            ids(&f.storage.get_tasks(filter).await.unwrap()),
            expected,
            "{status}"
        );
    }
}

#[tokio::test]
async fn get_tasks_filters_combine_with_and() {
    let f = three_tasks().await;
    let filter = TaskFilter {
        project_id: Some(1),
        id: Some(3),
        ..TaskFilter::default()
    };
    assert!(
        f.storage.get_tasks(filter).await.unwrap().is_empty(),
        "{:?}",
        f.storage.get_tasks(filter).await.unwrap()
    );
}

#[tokio::test]
async fn get_missing_task_returns_empty() {
    let f = three_tasks().await;
    let filter = TaskFilter {
        id: Some(42),
        ..TaskFilter::default()
    };
    assert!(
        f.storage.get_tasks(filter).await.unwrap().is_empty(),
        "{:?}",
        f.storage.get_tasks(filter).await.unwrap()
    );
}

#[tokio::test]
async fn get_tasks_skips_undecodable_rows() {
    let f = fixture().await;
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();
    f.storage.create_task(new_task(1)).await.unwrap();
    f.storage
        .create_task(NewTask {
            name: Some("good".to_owned()),
            ..new_task(1)
        })
        .await
        .unwrap();

    let pool = SqlitePool::connect(&f.config.url).await.unwrap();
    sqlx::query("UPDATE tasks SET status = 'BOGUS' WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let tasks = all_tasks(&f.storage).await;
    assert_eq!(ids(&tasks), [2]);
    assert_eq!(tasks[0].name.as_deref(), Some("good"));
}

#[tokio::test]
async fn get_task_returns_single_task_by_id() {
    let f = fixture().await;
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();
    let created = f.storage.create_task(new_task(1)).await.unwrap();

    let found = f.storage.get_task(1).await.unwrap();

    assert_eq!(found, created);
}

#[tokio::test]
async fn get_task_missing_returns_not_found() {
    let f = fixture().await;

    let err = f.storage.get_task(99).await.unwrap_err();

    assert!(matches!(err, StorageError::TaskNotFound(99)), "{err:?}");
}

async fn one_task(properties: Option<Value>) -> (Fixture, Task) {
    let f = fixture().await;
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();
    let created = f
        .storage
        .create_task(NewTask {
            name: Some("A".to_owned()),
            target_step: Some("s1".to_owned()),
            properties,
            ..new_task(1)
        })
        .await
        .unwrap();
    (f, created)
}

#[tokio::test]
async fn update_changes_only_provided_fields() {
    let (f, before) = one_task(Some(json!({"a": 1}))).await;

    let updated = f
        .storage
        .update_task(TaskUpdate {
            target_step: Some("s2".to_owned()),
            ..update(1)
        })
        .await
        .unwrap();

    assert_eq!(updated.target_step.as_deref(), Some("s2"));
    assert_eq!(updated.passed_steps, before.passed_steps);
    assert_eq!(updated.name.as_deref(), Some("A"));
    assert_eq!(updated.project_id, before.project_id);
    assert_eq!(updated.status, before.status);
    assert_eq!(updated.properties, before.properties);
    assert!(updated.updated_at >= before.updated_at);
    assert_eq!(updated.created_at, before.created_at);
    assert_eq!(task(&f.storage, 1).await, updated);
}

#[tokio::test]
async fn update_replaces_properties() {
    let (f, _) = one_task(Some(json!({"a": 1}))).await;

    let updated = f
        .storage
        .update_task(TaskUpdate {
            properties: Some(json!({"b": 2})),
            ..update(1)
        })
        .await
        .unwrap();

    assert_eq!(updated.properties, Some(json!({"b": 2})));
    assert_eq!(task(&f.storage, 1).await.properties, Some(json!({"b": 2})));
}

#[tokio::test]
async fn update_replaces_passed_steps() {
    let (f, before) = one_task(None).await;
    let steps = vec!["create_worktree".to_owned(), "checkout_branch".to_owned()];

    let updated = f
        .storage
        .update_task(TaskUpdate {
            passed_steps: Some(steps.clone()),
            ..update(1)
        })
        .await
        .unwrap();

    assert_eq!(updated.passed_steps, steps);
    assert_eq!(updated.target_step, before.target_step);
    assert_eq!(task(&f.storage, 1).await, updated);

    let kept = f
        .storage
        .update_task(TaskUpdate {
            target_step: Some("s2".to_owned()),
            ..update(1)
        })
        .await
        .unwrap();
    assert_eq!(kept.passed_steps, steps);

    let reset = f
        .storage
        .update_task(TaskUpdate {
            passed_steps: Some(Vec::new()),
            ..update(1)
        })
        .await
        .unwrap();
    assert!(reset.passed_steps.is_empty(), "{:?}", reset.passed_steps);
    assert_eq!(task(&f.storage, 1).await, reset);
}

#[tokio::test]
async fn stored_passed_steps_other_than_a_string_array_are_skipped() {
    let (f, _) = one_task(None).await;
    let pool = SqlitePool::connect(&f.config.url).await.unwrap();

    for stored in [r#"{"a": 1}"#, "[1, 2]", r#""create_worktree""#] {
        sqlx::query("UPDATE tasks SET passed_steps = jsonb(?1) WHERE id = 1")
            .bind(stored)
            .execute(&pool)
            .await
            .unwrap();

        let tasks = f.storage.get_tasks(TaskFilter::default()).await.unwrap();
        assert!(
            tasks.is_empty(),
            "should skip undecodable row for {stored}: {tasks:?}"
        );
    }
    pool.close().await;
}

#[test]
fn invalid_status_error_includes_task_id() {
    use garage_common::ParseTaskStatusError;

    let err = StorageError::InvalidStatus {
        id: 42,
        source: ParseTaskStatusError::new("BOGUS".to_owned()),
    };
    let message = err.to_string();
    assert!(message.contains("task 42"), "{message}");
    assert!(message.contains("invalid status"), "{message}");
}

#[test]
fn invalid_properties_error_includes_task_id() {
    let source = serde_json::from_str::<Value>("not-json").unwrap_err();
    let err = StorageError::InvalidProperties { id: 7, source };
    let message = err.to_string();
    assert!(message.contains("task 7"), "{message}");
    assert!(message.contains("properties"), "{message}");
}

#[tokio::test]
async fn update_status() {
    let (f, before) = one_task(None).await;
    assert_eq!(before.status, TaskStatus::Draft);

    let updated = f
        .storage
        .update_task(TaskUpdate {
            status: Some(TaskStatus::Finished),
            ..update(1)
        })
        .await
        .unwrap();

    assert_eq!(updated.status, TaskStatus::Finished);
}

#[tokio::test]
async fn update_moves_task_to_another_project() {
    let (f, _) = one_task(None).await;

    let updated = f
        .storage
        .update_task(TaskUpdate {
            project_id: Some(2),
            ..update(1)
        })
        .await
        .unwrap();

    assert_eq!(updated.project_id, 2);
}

#[tokio::test]
async fn update_with_only_id_changes_nothing() {
    let (f, before) = one_task(Some(json!({"a": 1}))).await;

    let returned = f.storage.update_task(update(1)).await.unwrap();

    assert_eq!(returned, before);
    assert_eq!(task(&f.storage, 1).await, before);
}

#[tokio::test]
async fn update_missing_task_fails_with_not_found() {
    let (f, _) = one_task(None).await;

    for request in [
        update(42),
        TaskUpdate {
            target_step: Some("s2".to_owned()),
            ..update(42)
        },
    ] {
        let err = f.storage.update_task(request).await.unwrap_err();
        assert!(matches!(err, StorageError::TaskNotFound(42)), "{err:?}");
        assert!(err.to_string().contains("not found"));
    }
}

#[tokio::test]
async fn update_to_missing_project_fails_and_keeps_task() {
    let (f, before) = one_task(None).await;

    let err = f
        .storage
        .update_task(TaskUpdate {
            project_id: Some(999),
            target_step: Some("s2".to_owned()),
            ..update(1)
        })
        .await
        .unwrap_err();

    assert!(matches!(err, StorageError::ProjectNotFound(999)), "{err:?}");
    assert_eq!(task(&f.storage, 1).await, before);
}

#[tokio::test]
async fn save_step_result_saves_when_active() {
    let (f, created) = one_task(None).await;
    f.storage
        .update_task(TaskUpdate {
            status: Some(TaskStatus::Active),
            ..update(created.id)
        })
        .await
        .unwrap();

    let result = f
        .storage
        .save_step_result(created.id, |_fresh| {
            Some(StepResultUpdate {
                status: TaskStatus::Finished,
                passed_steps: vec!["s1".to_owned()],
            })
        })
        .await
        .unwrap();

    let SaveStepResult::Saved(saved) = result else {
        panic!("expected Saved, got {result:?}");
    };
    assert_eq!(saved.status, TaskStatus::Finished);
    assert_eq!(saved.passed_steps, ["s1"]);
    assert_eq!(task(&f.storage, created.id).await, saved);
}

#[tokio::test]
async fn save_step_result_unchanged_when_not_active() {
    let (f, created) = one_task(None).await;
    f.storage
        .update_task(TaskUpdate {
            status: Some(TaskStatus::Active),
            ..update(created.id)
        })
        .await
        .unwrap();
    f.storage
        .update_task(TaskUpdate {
            status: Some(TaskStatus::Cancelled),
            ..update(created.id)
        })
        .await
        .unwrap();

    let result = f
        .storage
        .save_step_result(created.id, |_fresh| {
            panic!("decide must not be called when task is not ACTIVE");
        })
        .await
        .unwrap();

    let SaveStepResult::Unchanged(unchanged) = result else {
        panic!("expected Unchanged, got {result:?}");
    };
    assert_eq!(unchanged.status, TaskStatus::Cancelled);
    assert_eq!(task(&f.storage, created.id).await, unchanged);
}

#[tokio::test]
async fn save_step_result_unchanged_when_decide_returns_none() {
    let (f, created) = one_task(None).await;
    f.storage
        .update_task(TaskUpdate {
            status: Some(TaskStatus::Active),
            ..update(created.id)
        })
        .await
        .unwrap();

    let result = f
        .storage
        .save_step_result(created.id, |_fresh| None)
        .await
        .unwrap();

    let SaveStepResult::Unchanged(unchanged) = result else {
        panic!("expected Unchanged, got {result:?}");
    };
    assert_eq!(unchanged.status, TaskStatus::Active);
    assert_eq!(task(&f.storage, created.id).await, unchanged);
}

#[tokio::test]
async fn save_step_result_only_writes_status_and_passed_steps() {
    let (f, created) = one_task(Some(json!({"branch": "main"}))).await;
    f.storage
        .update_task(TaskUpdate {
            status: Some(TaskStatus::Active),
            name: Some("original-name".to_owned()),
            target_step: Some("original-target".to_owned()),
            ..update(created.id)
        })
        .await
        .unwrap();

    let result = f
        .storage
        .save_step_result(created.id, |_fresh| {
            Some(StepResultUpdate {
                status: TaskStatus::Finished,
                passed_steps: vec!["s1".to_owned()],
            })
        })
        .await
        .unwrap();

    let SaveStepResult::Saved(saved) = result else {
        panic!("expected Saved, got {result:?}");
    };
    assert_eq!(saved.status, TaskStatus::Finished);
    assert_eq!(saved.passed_steps, ["s1"]);
    assert_eq!(saved.name.as_deref(), Some("original-name"));
    assert_eq!(saved.target_step.as_deref(), Some("original-target"));
    assert_eq!(saved.properties, Some(json!({"branch": "main"})));
    assert_eq!(saved.project_id, created.project_id);
}

#[tokio::test]
async fn save_step_result_with_null_passed_steps() {
    let f = fixture().await;
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();
    let created = f
        .storage
        .create_task(NewTask {
            status: Some(TaskStatus::Active),
            target_step: Some("s1".to_owned()),
            ..new_task(1)
        })
        .await
        .unwrap();
    let pool = SqlitePool::connect(&f.config.url).await.unwrap();
    sqlx::query("UPDATE tasks SET passed_steps = NULL WHERE id = ?1")
        .bind(created.id)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let result = f
        .storage
        .save_step_result(created.id, |fresh| {
            assert_eq!(fresh.passed_steps, Vec::<String>::new());
            Some(StepResultUpdate {
                status: TaskStatus::Finished,
                passed_steps: vec!["s1".to_owned()],
            })
        })
        .await
        .unwrap();

    let SaveStepResult::Saved(saved) = result else {
        panic!("expected Saved, got {result:?}");
    };
    assert_eq!(saved.status, TaskStatus::Finished);
    assert_eq!(saved.passed_steps, ["s1"]);
}

#[tokio::test]
async fn save_step_result_decide_sees_fresh_state() {
    let (f, created) = one_task(None).await;
    f.storage
        .update_task(TaskUpdate {
            status: Some(TaskStatus::Active),
            passed_steps: Some(vec!["a".to_owned()]),
            target_step: Some("c".to_owned()),
            ..update(created.id)
        })
        .await
        .unwrap();

    let result = f
        .storage
        .save_step_result(created.id, |fresh| {
            assert_eq!(fresh.passed_steps, ["a"]);
            assert_eq!(fresh.target_step.as_deref(), Some("c"));
            let mut passed = fresh.passed_steps.clone();
            passed.push("b".to_owned());
            Some(StepResultUpdate {
                status: TaskStatus::Active,
                passed_steps: passed,
            })
        })
        .await
        .unwrap();

    let SaveStepResult::Saved(saved) = result else {
        panic!("expected Saved, got {result:?}");
    };
    assert_eq!(saved.passed_steps, ["a", "b"]);
    assert_eq!(saved.target_step.as_deref(), Some("c"));
}

#[tokio::test]
async fn save_step_result_not_found() {
    let f = fixture().await;

    let err = f
        .storage
        .save_step_result(999, |_| {
            Some(StepResultUpdate {
                status: TaskStatus::Draft,
                passed_steps: Vec::new(),
            })
        })
        .await
        .unwrap_err();

    assert!(matches!(err, StorageError::TaskNotFound(999)), "{err:?}");
}

#[tokio::test]
async fn set_property_keeps_other_keys() {
    let (f, before) = one_task(Some(json!({"branch": "main"}))).await;

    let updated = f
        .storage
        .set_task_property(property(1, "prd_path", json!("/path/to/prd.md")))
        .await
        .unwrap();

    assert_eq!(
        updated.properties,
        Some(json!({"branch": "main", "prd_path": "/path/to/prd.md"}))
    );
    assert_eq!(updated.name, before.name);
    assert_eq!(updated.target_step, before.target_step);
    assert_eq!(updated.status, before.status);
    assert_eq!(updated.created_at, before.created_at);
    assert!(updated.updated_at >= before.updated_at);
    assert_eq!(task(&f.storage, 1).await, updated);
}

#[tokio::test]
async fn set_property_overwrites_existing_key() {
    let (f, _) = one_task(Some(json!({"prd_path": "/old.md", "nested": {"a": 1}}))).await;

    f.storage
        .set_task_property(property(1, "prd_path", json!("/new.md")))
        .await
        .unwrap();
    let updated = f
        .storage
        .set_task_property(property(1, "nested", json!({"b": 2})))
        .await
        .unwrap();

    assert_eq!(
        updated.properties,
        Some(json!({"prd_path": "/new.md", "nested": {"b": 2}}))
    );
    assert_eq!(task(&f.storage, 1).await, updated);
}

#[tokio::test]
async fn set_property_creates_missing_properties() {
    for properties in [None, Some(Value::Null)] {
        let (f, _) = one_task(properties.clone()).await;

        let updated = f
            .storage
            .set_task_property(property(1, "prd_path", json!("/path/to/prd.md")))
            .await
            .unwrap();

        assert_eq!(
            updated.properties,
            Some(json!({"prd_path": "/path/to/prd.md"})),
            "{properties:?}"
        );
        assert_eq!(task(&f.storage, 1).await, updated);
    }
}

#[tokio::test]
async fn set_property_takes_characters_other_than_dots_literally() {
    let (f, _) = one_task(Some(json!({"a": {"b": 1}}))).await;
    let keys = ["a[0]", r#"say "hi""#, r"back\slash", "$", "é", " "];

    for key in keys {
        f.storage
            .set_task_property(property(1, key, json!(key)))
            .await
            .unwrap();
    }

    let mut expected = json!({"a": {"b": 1}});
    for key in keys {
        expected[key] = json!(key);
    }
    assert_eq!(task(&f.storage, 1).await.properties, Some(expected));
}

#[tokio::test]
async fn set_property_with_dotted_key_sets_nested_value_keeping_siblings() {
    let (f, before) = one_task(Some(json!({"specs": {"author": "me"}, "x": 1}))).await;

    let updated = f
        .storage
        .set_task_property(property(
            1,
            "specs.proposal_path",
            json!("./proposals/1.md"),
        ))
        .await
        .unwrap();

    assert_eq!(
        updated.properties,
        Some(json!({"specs": {"author": "me", "proposal_path": "./proposals/1.md"}, "x": 1}))
    );
    assert_eq!(updated.name, before.name);
    assert_eq!(updated.target_step, before.target_step);
    assert_eq!(updated.status, before.status);
    assert_eq!(updated.created_at, before.created_at);
    assert!(updated.updated_at >= before.updated_at);
    assert_eq!(task(&f.storage, 1).await, updated);
}

#[tokio::test]
async fn set_property_creates_missing_objects_on_the_path() {
    let cases = [
        (
            Some(json!({"x": 1})),
            json!({"x": 1, "a": {"b": {"c": "v"}}}),
        ),
        (
            Some(json!({"a": {"y": 2}})),
            json!({"a": {"y": 2, "b": {"c": "v"}}}),
        ),
        (None, json!({"a": {"b": {"c": "v"}}})),
        (Some(Value::Null), json!({"a": {"b": {"c": "v"}}})),
    ];

    for (properties, expected) in cases {
        let (f, _) = one_task(properties.clone()).await;

        let updated = f
            .storage
            .set_task_property(property(1, "a.b.c", json!("v")))
            .await
            .unwrap();

        assert_eq!(updated.properties, Some(expected), "{properties:?}");
        assert_eq!(task(&f.storage, 1).await, updated);
    }
}

#[tokio::test]
async fn set_property_replaces_existing_nested_value_of_any_type() {
    for existing in [json!("old"), json!({"deep": 1}), json!([1]), Value::Null] {
        let (f, _) = one_task(Some(json!({"specs": {"path": existing, "keep": true}}))).await;

        let updated = f
            .storage
            .set_task_property(property(1, "specs.path", json!("new")))
            .await
            .unwrap();

        assert_eq!(
            updated.properties,
            Some(json!({"specs": {"path": "new", "keep": true}})),
            "{existing}"
        );
    }
}

#[tokio::test]
async fn set_property_through_a_non_object_fails_and_keeps_task() {
    let cases = [
        (json!({"specs": "x"}), "specs.proposal_path", "specs"),
        (json!({"specs": [1]}), "specs.proposal_path", "specs"),
        (json!({"specs": null}), "specs.proposal_path", "specs"),
        (json!({"a": {"b": 5}}), "a.b.c", "a.b"),
        (json!({"a": {"b": "x"}}), "a.b.c.d", "a.b"),
    ];

    for (properties, key, blocked) in cases {
        let (f, before) = one_task(Some(properties.clone())).await;

        let err = f
            .storage
            .set_task_property(property(1, key, json!("v")))
            .await
            .unwrap_err();

        assert!(
            matches!(&err, StorageError::PropertyNotObject { id: 1, key } if key == blocked),
            "{properties} {key}: {err:?}"
        );
        assert_eq!(
            err.to_string(),
            format!("property '{blocked}' of task 1 is not a JSON object")
        );
        assert_eq!(task(&f.storage, 1).await, before);
    }
}

#[tokio::test]
async fn set_property_with_reserved_key_fails_and_keeps_task() {
    for key in ["garage", "garage.key", "garage.task_id"] {
        let (f, before) = one_task(Some(json!({"a": 1}))).await;

        let err = f
            .storage
            .set_task_property(property(1, key, json!("v")))
            .await
            .unwrap_err();

        assert!(
            matches!(err, StorageError::ReservedProperty),
            "{key}: {err:?}"
        );
        assert_eq!(err.to_string(), "property 'garage' is reserved for Garage");
        assert_eq!(task(&f.storage, 1).await, before);
    }
}

async fn store_legacy_properties(f: &Fixture, id: i64, properties: &Value) {
    let pool = SqlitePool::connect(&f.config.url).await.unwrap();
    sqlx::query("UPDATE tasks SET properties = jsonb(?1) WHERE id = ?2")
        .bind(properties.to_string())
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
async fn set_property_keeps_legacy_garage_and_dotted_keys() {
    let (f, _) = one_task(None).await;
    store_legacy_properties(&f, 1, &json!({"garage": {"task_id": 99}})).await;

    let updated = f
        .storage
        .set_task_property(property(1, "a", json!("v")))
        .await
        .unwrap();

    assert_eq!(
        updated.properties,
        Some(json!({"garage": {"task_id": 99}, "a": "v"}))
    );

    store_legacy_properties(&f, 1, &json!({"specs.proposal_path": "old"})).await;

    let updated = f
        .storage
        .set_task_property(property(1, "specs.proposal_path", json!("new")))
        .await
        .unwrap();

    assert_eq!(
        updated.properties,
        Some(json!({"specs.proposal_path": "old", "specs": {"proposal_path": "new"}}))
    );
}

#[tokio::test]
async fn create_task_with_reserved_property_fails_without_creating_it() {
    let f = fixture().await;
    f.storage
        .create_project(project("/work/test"))
        .await
        .unwrap();

    for properties in [
        json!({"garage": {"task_id": 5}}),
        json!({"a": 1, "garage": 1}),
    ] {
        let err = f
            .storage
            .create_task(NewTask {
                properties: Some(properties.clone()),
                ..new_task(1)
            })
            .await
            .unwrap_err();

        assert!(
            matches!(err, StorageError::ReservedProperty),
            "{properties}: {err:?}"
        );
    }
    let tasks = all_tasks(&f.storage).await;
    assert!(tasks.is_empty(), "{tasks:?}");
}

#[tokio::test]
async fn update_task_with_reserved_property_fails_and_keeps_task() {
    let (f, before) = one_task(Some(json!({"a": 1}))).await;

    let err = f
        .storage
        .update_task(TaskUpdate {
            properties: Some(json!({"garage": 1})),
            name: Some("renamed".to_owned()),
            ..update(1)
        })
        .await
        .unwrap_err();

    assert!(matches!(err, StorageError::ReservedProperty), "{err:?}");
    assert_eq!(task(&f.storage, 1).await, before);
}

#[tokio::test]
async fn nested_garage_keys_and_git_are_ordinary_properties() {
    let (f, _) = one_task(None).await;

    let created = f
        .storage
        .create_task(NewTask {
            properties: Some(json!({"a": {"garage": 1}})),
            ..new_task(1)
        })
        .await
        .unwrap();
    let updated = f
        .storage
        .update_task(TaskUpdate {
            properties: Some(json!({"git": {"branch": "x"}})),
            ..update(1)
        })
        .await
        .unwrap();
    let nested = f
        .storage
        .set_task_property(property(1, "git.garage", json!("y")))
        .await
        .unwrap();

    assert_eq!(created.properties, Some(json!({"a": {"garage": 1}})));
    assert_eq!(updated.properties, Some(json!({"git": {"branch": "x"}})));
    assert_eq!(
        nested.properties,
        Some(json!({"git": {"branch": "x", "garage": "y"}}))
    );
}

#[tokio::test]
async fn set_property_on_missing_task_fails_with_not_found() {
    let (f, _) = one_task(None).await;

    let err = f
        .storage
        .set_task_property(property(999, "k", json!("v")))
        .await
        .unwrap_err();

    assert!(matches!(err, StorageError::TaskNotFound(999)), "{err:?}");
    assert!(err.to_string().contains("not found"));
}

#[tokio::test]
async fn set_property_on_non_object_properties_fails_and_keeps_task() {
    for properties in [json!([1, 2]), json!("text"), json!(42), json!(true)] {
        let (f, before) = one_task(Some(properties.clone())).await;

        let err = f
            .storage
            .set_task_property(property(1, "k", json!("v")))
            .await
            .unwrap_err();

        assert!(
            matches!(err, StorageError::PropertiesNotObject(1)),
            "{properties}: {err:?}"
        );
        assert_eq!(task(&f.storage, 1).await, before);
    }
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).unwrap()
}

#[tokio::test]
async fn connect_adds_next_process_at_equal_to_created_at() {
    let dir = TempDir::new().unwrap();
    let config = StorageConfig {
        url: format!("sqlite://{}", dir.path().join("old.db").display()),
        ..StorageConfig::default()
    };
    let pool = SqlitePool::connect(&format!("{}?mode=rwc", config.url))
        .await
        .unwrap();
    for statement in [
        "CREATE TABLE projects (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT,
            directory TEXT NOT NULL,
            created_at INTEGER NOT NULL
        )",
        "CREATE TABLE tasks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects(id),
            name TEXT,
            status TEXT NOT NULL,
            target_step TEXT,
            passed_steps JSONB,
            properties JSONB,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        )",
        "INSERT INTO projects (name, directory, created_at) VALUES ('Old', '/work/old', 1700000000)",
        "INSERT INTO tasks (project_id, status, passed_steps, created_at, updated_at)
         VALUES (1, 'ACTIVE', jsonb('[]'), 1700000000, 1700000100)",
        "INSERT INTO tasks (project_id, status, passed_steps, created_at, updated_at)
         VALUES (1, 'DRAFT', jsonb('[]'), 1700000500, 1700000600)",
        "PRAGMA user_version = 3",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    pool.close().await;

    let storage = Storage::connect(&config).await.unwrap();
    storage.close().await;
    let storage = Storage::connect(&config).await.unwrap();

    assert_eq!(storage.schema_version().await.unwrap(), 4);
    let tasks = all_tasks(&storage).await;
    assert_eq!(ids(&tasks), [1, 2]);
    assert_eq!(tasks[0].next_process_at, at(1_700_000_000));
    assert_eq!(tasks[1].next_process_at, at(1_700_000_500));
    let ready = TaskFilter {
        status: Some(TaskStatus::Active),
        ready_at: Some(Utc::now()),
        ..TaskFilter::default()
    };
    assert_eq!(ids(&storage.get_tasks(ready).await.unwrap()), [1]);
    let pool = SqlitePool::connect(&config.url).await.unwrap();
    let stored: Vec<Option<i64>> =
        sqlx::query_scalar("SELECT next_process_at FROM tasks ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    assert_eq!(stored, [Some(1_700_000_000), Some(1_700_000_500)]);
}

#[tokio::test]
async fn new_tables_declare_next_process_at_without_defaults() {
    let f = fixture().await;
    let pool = SqlitePool::connect(&f.config.url).await.unwrap();
    let (declared_type, not_null, default): (String, bool, Option<String>) = sqlx::query_as(
        "SELECT type, \"notnull\", dflt_value FROM pragma_table_info('tasks')
         WHERE name = 'next_process_at'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;

    assert_eq!(declared_type, "INTEGER");
    assert!(!not_null);
    assert_eq!(default, None);
}

#[tokio::test]
async fn ready_at_filter_returns_tasks_due_by_that_time_in_id_order() {
    let f = three_tasks().await;
    let created = task(&f.storage, 1).await.created_at;
    for (id, until) in [
        (1, created + TimeDelta::seconds(60)),
        (2, created),
        (3, created - TimeDelta::seconds(60)),
    ] {
        f.storage.postpone_task(id, until).await.unwrap();
    }

    for (ready_at, expected) in [
        (created - TimeDelta::seconds(61), &[][..]),
        (created - TimeDelta::seconds(60), &[3]),
        (created, &[2, 3]),
        (created + TimeDelta::seconds(59), &[2, 3]),
        (created + TimeDelta::seconds(60), &[1, 2, 3]),
    ] {
        let filter = TaskFilter {
            ready_at: Some(ready_at),
            ..TaskFilter::default()
        };
        assert_eq!(
            ids(&f.storage.get_tasks(filter).await.unwrap()),
            expected,
            "{ready_at}"
        );
    }
}

#[tokio::test]
async fn ready_at_filter_combines_with_status() {
    let f = three_tasks().await;
    for id in [1, 2] {
        f.storage
            .update_task(TaskUpdate {
                status: Some(TaskStatus::Active),
                ..update(id)
            })
            .await
            .unwrap();
    }
    let later = Utc::now() + TimeDelta::seconds(30);
    f.storage.postpone_task(2, later).await.unwrap();

    let filter = TaskFilter {
        status: Some(TaskStatus::Active),
        ready_at: Some(Utc::now()),
        ..TaskFilter::default()
    };

    assert_eq!(ids(&f.storage.get_tasks(filter).await.unwrap()), [1]);
}

#[tokio::test]
async fn postpone_task_writes_only_next_process_at() {
    let (f, created) = one_task(Some(json!({"branch": "main"}))).await;
    let edited = f
        .storage
        .update_task(TaskUpdate {
            status: Some(TaskStatus::Active),
            target_step: Some("edited".to_owned()),
            passed_steps: Some(vec!["s1".to_owned()]),
            properties: Some(json!({"branch": "edited"})),
            ..update(created.id)
        })
        .await
        .unwrap();
    let until = at(Utc::now().timestamp() + 30);

    let postponed = f.storage.postpone_task(created.id, until).await.unwrap();

    assert_eq!(postponed.next_process_at, until);
    assert_eq!(
        postponed,
        Task {
            next_process_at: until,
            ..edited
        }
    );
    assert_eq!(task(&f.storage, created.id).await, postponed);
}

#[tokio::test]
async fn postpone_missing_task_fails_with_not_found() {
    let f = fixture().await;

    let err = f.storage.postpone_task(42, Utc::now()).await.unwrap_err();

    assert!(matches!(err, StorageError::TaskNotFound(42)), "{err:?}");
}

#[tokio::test]
async fn edits_keep_next_process_at() {
    let (f, created) = one_task(Some(json!({"branch": "main"}))).await;
    let until = at(Utc::now().timestamp() + 300);
    f.storage.postpone_task(created.id, until).await.unwrap();

    for status in [TaskStatus::Draft, TaskStatus::Active] {
        let updated = f
            .storage
            .update_task(TaskUpdate {
                status: Some(status),
                target_step: Some("s2".to_owned()),
                properties: Some(json!({"b": 1})),
                ..update(created.id)
            })
            .await
            .unwrap();
        assert_eq!(updated.next_process_at, until, "{status}");
    }
    let with_property = f
        .storage
        .set_task_property(property(created.id, "c", json!("v")))
        .await
        .unwrap();
    assert_eq!(with_property.next_process_at, until);
    let saved = f
        .storage
        .save_step_result(created.id, |fresh| {
            Some(StepResultUpdate {
                status: TaskStatus::Active,
                passed_steps: fresh.passed_steps.clone(),
            })
        })
        .await
        .unwrap();
    let SaveStepResult::Saved(saved) = saved else {
        panic!("expected Saved, got {saved:?}");
    };
    assert_eq!(saved.next_process_at, until);
}
