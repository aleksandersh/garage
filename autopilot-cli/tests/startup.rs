use std::path::Path;
use std::process::{Command, Output};

use autopilot_common::{NewTask, StorageConfig, TaskFilter};
use autopilot_storage::Storage;
use tempfile::TempDir;

const DB_VARS: [&str; 2] = ["AUTOPILOT_DB_URL", "AUTOPILOT_DB_MAX_CONNECTIONS"];

fn run_cli(dir: &Path, vars: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_autopilot-cli"));
    command.current_dir(dir);
    for var in DB_VARS {
        command.env_remove(var);
    }
    command.envs(vars.iter().copied());
    command.output().unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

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

    let output = run_cli(dir.path(), &[]);

    assert!(output.status.success(), "{}", stderr(&output));
    let db = dir.path().join("autopilot.db");
    assert!(db.exists());
    assert_eq!(table_names(&db).await, ["projects", "tasks"]);
}

#[tokio::test]
async fn uses_database_url_from_environment() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("x.db");

    let output = run_cli(dir.path(), &[("AUTOPILOT_DB_URL", &sqlite_url(&db))]);

    assert!(output.status.success(), "{}", stderr(&output));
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
    let project = storage.create_project(Some("Alpha")).await.unwrap();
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

    let output = run_cli(dir.path(), &[]);

    assert!(output.status.success(), "{}", stderr(&output));
    let storage = Storage::connect(&config).await.unwrap();
    assert_eq!(
        storage.get_tasks(TaskFilter::default()).await.unwrap(),
        before
    );
}

#[test]
fn rejects_invalid_max_connections() {
    let dir = TempDir::new().unwrap();

    for value in ["abc", "0", "-1", ""] {
        let output = run_cli(dir.path(), &[("AUTOPILOT_DB_MAX_CONNECTIONS", value)]);

        assert!(!output.status.success(), "accepted {value:?}");
        assert!(
            stderr(&output).contains("AUTOPILOT_DB_MAX_CONNECTIONS"),
            "{}",
            stderr(&output)
        );
    }
    assert!(!dir.path().join("autopilot.db").exists());
}

#[test]
fn reports_url_when_database_cannot_be_opened() {
    let dir = TempDir::new().unwrap();
    let url = sqlite_url(&dir.path().join("missing").join("x.db"));

    let output = run_cli(dir.path(), &[("AUTOPILOT_DB_URL", &url)]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains(&url), "{}", stderr(&output));
}
