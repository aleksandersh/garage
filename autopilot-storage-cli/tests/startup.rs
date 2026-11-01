mod support;

use std::path::Path;

use autopilot_common::{NewProject, NewTask, StorageConfig, TaskFilter};
use autopilot_storage::Storage;
use serde_json::json;
use support::{fails, run, succeeds};
use tempfile::TempDir;

const GET_PROJECTS: [&str; 2] = ["projects", "get"];

fn sqlite_url(path: &Path) -> String {
    format!("sqlite://{}", path.display())
}

async fn table_names(db: &Path) -> Vec<String> {
    let pool = sqlx::SqlitePool::connect(&sqlite_url(db)).await.unwrap();
    let names = sqlx::query_scalar(
        "SELECT name FROM sqlite_master
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
         ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    names
}

#[tokio::test]
async fn creates_default_database_in_working_directory() {
    let dir = TempDir::new().unwrap();

    let output = run(dir.path(), &[], &GET_PROJECTS);

    assert_eq!(succeeds(&output), json!([]));
    let db = dir.path().join("autopilot.db");
    assert!(db.exists());
    assert_eq!(table_names(&db).await, ["projects", "tasks"]);
}

#[tokio::test]
async fn uses_database_url_from_environment() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("x.db");

    let output = run(
        dir.path(),
        &[("AUTOPILOT_DB_URL", &sqlite_url(&db))],
        &GET_PROJECTS,
    );

    assert_eq!(succeeds(&output), json!([]));
    assert_eq!(table_names(&db).await, ["projects", "tasks"]);
    assert!(!dir.path().join("autopilot.db").exists());
}

#[tokio::test]
async fn rerun_keeps_existing_rows() {
    let dir = TempDir::new().unwrap();
    let config = StorageConfig {
        url: sqlite_url(&dir.path().join("autopilot.db")),
        ..StorageConfig::default()
    };
    let storage = Storage::connect(&config).await.unwrap();
    let project = storage
        .create_project(NewProject {
            name: Some("Alpha".to_owned()),
            ..NewProject::default()
        })
        .await
        .unwrap();
    for name in ["one", "two"] {
        storage
            .create_task(NewTask {
                project_id: project.id,
                name: Some(name.to_owned()),
                ..NewTask::default()
            })
            .await
            .unwrap();
    }
    let before = storage.get_tasks(TaskFilter::default()).await.unwrap();
    storage.close().await;

    let output = run(dir.path(), &[], &GET_PROJECTS);

    assert_eq!(succeeds(&output)[0]["name"], "Alpha");
    let storage = Storage::connect(&config).await.unwrap();
    assert_eq!(
        storage.get_tasks(TaskFilter::default()).await.unwrap(),
        before
    );
}

#[test]
fn rejects_invalid_max_connections() {
    let dir = TempDir::new().unwrap();
    let commands: [&[&str]; 2] = [&GET_PROJECTS, &["tasks", "add", "--project_id", "1"]];

    for command in commands {
        for value in ["abc", "0", "-1", ""] {
            let output = run(
                dir.path(),
                &[("AUTOPILOT_DB_MAX_CONNECTIONS", value)],
                command,
            );

            let stderr = fails(&output, 1);
            assert!(
                stderr.contains("AUTOPILOT_DB_MAX_CONNECTIONS"),
                "{command:?} {value:?}: {stderr}"
            );
        }
    }
    assert!(!dir.path().join("autopilot.db").exists());
}

#[test]
fn reports_url_when_database_cannot_be_opened() {
    let dir = TempDir::new().unwrap();
    let url = sqlite_url(&dir.path().join("missing").join("x.db"));

    let output = run(dir.path(), &[("AUTOPILOT_DB_URL", &url)], &GET_PROJECTS);

    let stderr = fails(&output, 1);
    assert!(stderr.contains(&url), "{stderr}");
}

#[test]
fn missing_command_prints_usage_without_touching_database() {
    let dir = TempDir::new().unwrap();
    let commands: [&[&str]; 3] = [&[], &["projects"], &["tasks"]];

    for command in commands {
        let output = run(dir.path(), &[], command);

        let stderr = fails(&output, 2);
        assert!(
            stderr.contains("Usage: autopilot-storage"),
            "{command:?}: {stderr}"
        );
    }
    assert!(!dir.path().join("autopilot.db").exists());
}
