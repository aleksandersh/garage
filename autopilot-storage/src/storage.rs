use std::str::FromStr;

use autopilot_common::{
    NewProject, NewTask, ParseTaskStatusError, Project, ProjectFilter, StorageConfig, Task,
    TaskFilter, TaskProperty, TaskStatus, TaskUpdate,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::error::ErrorKind;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool, SqlitePoolOptions};

const SCHEMA: [&str; 3] = [
    "CREATE TABLE IF NOT EXISTS projects (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT,
        directory TEXT,
        created_at INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS tasks (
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
    "CREATE INDEX IF NOT EXISTS idx_tasks_project_id ON tasks(project_id)",
];

const ADDED_COLUMNS: [(&str, &str, &str); 2] = [
    (
        "projects",
        "directory",
        "ALTER TABLE projects ADD COLUMN directory TEXT",
    ),
    (
        "tasks",
        "passed_steps",
        "ALTER TABLE tasks ADD COLUMN passed_steps JSONB",
    ),
];

const RENAMED_COLUMNS: [(&str, &str, &str); 2] = [
    (
        "tasks",
        "stage",
        "ALTER TABLE tasks RENAME COLUMN stage TO step",
    ),
    (
        "tasks",
        "step",
        "ALTER TABLE tasks RENAME COLUMN step TO target_step",
    ),
];

macro_rules! project_columns {
    () => {
        "id, name, directory, created_at"
    };
}

macro_rules! task_columns {
    () => {
        "id, project_id, name, status, target_step, json(passed_steps) AS passed_steps, \
         json(metadata) AS metadata, created_at, updated_at"
    };
}

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("failed to open database '{url}'")]
    Open {
        url: String,
        #[source]
        source: sqlx::Error,
    },
    #[error("task {0} not found")]
    TaskNotFound(i64),
    #[error("project {0} not found")]
    ProjectNotFound(i64),
    #[error("stored task has an invalid status")]
    InvalidStatus(#[from] ParseTaskStatusError),
    #[error("metadata of task {0} is not a JSON object")]
    MetadataNotObject(i64),
    #[error("stored passed steps of task {0} are not a JSON array of strings")]
    InvalidPassedSteps(i64),
    #[error("stored task metadata is not valid JSON")]
    InvalidMetadata(#[from] serde_json::Error),
    #[error("stored timestamp {0} is out of range")]
    InvalidTimestamp(i64),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub struct Storage {
    pool: SqlitePool,
}

impl Storage {
    pub async fn connect(config: &StorageConfig) -> Result<Self, StorageError> {
        let open_error = |source| StorageError::Open {
            url: config.url.clone(),
            source,
        };

        let options = SqliteConnectOptions::from_str(&config.url)
            .map_err(open_error)?
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(config.max_connections.get())
            .connect_with(options)
            .await
            .map_err(open_error)?;

        let storage = Self { pool };
        storage.create_schema().await.map_err(open_error)?;
        Ok(storage)
    }

    async fn create_schema(&self) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for statement in SCHEMA {
            sqlx::query(statement).execute(&mut *tx).await?;
        }
        for (table, column, add_column) in ADDED_COLUMNS {
            if !column_exists(&mut tx, table, column).await? {
                sqlx::query(add_column).execute(&mut *tx).await?;
            }
        }
        for (table, old_column, rename_column) in RENAMED_COLUMNS {
            if column_exists(&mut tx, table, old_column).await? {
                sqlx::query(rename_column).execute(&mut *tx).await?;
            }
        }
        tx.commit().await
    }

    pub async fn close(self) {
        self.pool.close().await;
    }

    pub async fn create_project(&self, project: NewProject) -> Result<Project, StorageError> {
        let row: ProjectRow = sqlx::query_as(concat!(
            "INSERT INTO projects (name, directory, created_at) VALUES (?, ?, ?)
             RETURNING ",
            project_columns!()
        ))
        .bind(project.name)
        .bind(project.directory)
        .bind(now())
        .fetch_one(&self.pool)
        .await?;

        row.try_into()
    }

    pub async fn get_projects(&self, filter: ProjectFilter) -> Result<Vec<Project>, StorageError> {
        let rows: Vec<ProjectRow> = sqlx::query_as(concat!(
            "SELECT ",
            project_columns!(),
            " FROM projects
             WHERE ?1 IS NULL OR id = ?1
             ORDER BY id"
        ))
        .bind(filter.id)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(Project::try_from).collect()
    }

    pub async fn create_task(&self, task: NewTask) -> Result<Task, StorageError> {
        let now = now();
        let row: TaskRow = sqlx::query_as(concat!(
            "INSERT INTO tasks (
                project_id, name, status, target_step, passed_steps, metadata, created_at, updated_at
             )
             VALUES (?, ?, ?, ?, jsonb('[]'), jsonb(?), ?, ?)
             RETURNING ",
            task_columns!()
        ))
        .bind(task.project_id)
        .bind(task.name)
        .bind(task.status.unwrap_or_default().as_str())
        .bind(task.target_step)
        .bind(task.metadata.map(|metadata| metadata.to_string()))
        .bind(now)
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|err| project_error(err, task.project_id))?;

        row.try_into()
    }

    pub async fn get_tasks(&self, filter: TaskFilter) -> Result<Vec<Task>, StorageError> {
        let rows: Vec<TaskRow> = sqlx::query_as(concat!(
            "SELECT ",
            task_columns!(),
            " FROM tasks
             WHERE (?1 IS NULL OR project_id = ?1)
               AND (?2 IS NULL OR id = ?2)
               AND (?3 IS NULL OR status = ?3)
             ORDER BY id"
        ))
        .bind(filter.project_id)
        .bind(filter.id)
        .bind(filter.status.map(TaskStatus::as_str))
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(Task::try_from).collect()
    }

    async fn get_task(&self, id: i64) -> Result<Task, StorageError> {
        let filter = TaskFilter {
            id: Some(id),
            ..TaskFilter::default()
        };
        self.get_tasks(filter)
            .await?
            .pop()
            .ok_or(StorageError::TaskNotFound(id))
    }

    pub async fn update_task(&self, update: TaskUpdate) -> Result<Task, StorageError> {
        let id = update.id;
        if update.is_empty() {
            return self.get_task(id).await;
        }

        let project_id = update.project_id;
        let row: Option<TaskRow> = sqlx::query_as(concat!(
            "UPDATE tasks SET
                project_id = COALESCE(?1, project_id),
                name = COALESCE(?2, name),
                target_step = COALESCE(?3, target_step),
                passed_steps = COALESCE(jsonb(?4), passed_steps),
                status = COALESCE(?5, status),
                metadata = COALESCE(jsonb(?6), metadata),
                updated_at = ?7
             WHERE id = ?8
             RETURNING ",
            task_columns!()
        ))
        .bind(project_id)
        .bind(update.name)
        .bind(update.target_step)
        .bind(
            update
                .passed_steps
                .map(|passed_steps| Value::from(passed_steps).to_string()),
        )
        .bind(update.status.map(TaskStatus::as_str))
        .bind(update.metadata.map(|metadata| metadata.to_string()))
        .bind(now())
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| match project_id {
            Some(project_id) => project_error(err, project_id),
            None => err.into(),
        })?;

        row.ok_or(StorageError::TaskNotFound(id))?.try_into()
    }

    pub async fn set_task_property(&self, property: TaskProperty) -> Result<Task, StorageError> {
        let id = property.task_id;
        let path = format!("$.{}", Value::String(property.key));
        let row: Option<TaskRow> = sqlx::query_as(concat!(
            "UPDATE tasks SET
                metadata = jsonb_set(
                    IIF(json_type(metadata) = 'object', metadata, jsonb_object()),
                    ?1,
                    jsonb(?2)
                ),
                updated_at = ?3
             WHERE id = ?4
               AND (metadata IS NULL OR json_type(metadata) IN ('object', 'null'))
             RETURNING ",
            task_columns!()
        ))
        .bind(path)
        .bind(property.value.to_string())
        .bind(now())
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(row) => row.try_into(),
            None => {
                self.get_task(id).await?;
                Err(StorageError::MetadataNotObject(id))
            }
        }
    }
}

async fn column_exists(
    connection: &mut SqliteConnection,
    table: &str,
    column: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)")
        .bind(table)
        .bind(column)
        .fetch_one(connection)
        .await
}

fn project_error(err: sqlx::Error, project_id: i64) -> StorageError {
    let is_fk_violation = err
        .as_database_error()
        .is_some_and(|db_err| matches!(db_err.kind(), ErrorKind::ForeignKeyViolation));
    if is_fk_violation {
        StorageError::ProjectNotFound(project_id)
    } else {
        err.into()
    }
}

fn now() -> i64 {
    Utc::now().timestamp()
}

fn timestamp(seconds: i64) -> Result<DateTime<Utc>, StorageError> {
    DateTime::from_timestamp(seconds, 0).ok_or(StorageError::InvalidTimestamp(seconds))
}

#[derive(sqlx::FromRow)]
struct ProjectRow {
    id: i64,
    name: Option<String>,
    directory: Option<String>,
    created_at: i64,
}

impl TryFrom<ProjectRow> for Project {
    type Error = StorageError;

    fn try_from(row: ProjectRow) -> Result<Self, Self::Error> {
        Ok(Project {
            id: row.id,
            name: row.name,
            directory: row.directory,
            created_at: timestamp(row.created_at)?,
        })
    }
}

#[derive(sqlx::FromRow)]
struct TaskRow {
    id: i64,
    project_id: i64,
    name: Option<String>,
    status: String,
    target_step: Option<String>,
    passed_steps: Option<String>,
    metadata: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl TryFrom<TaskRow> for Task {
    type Error = StorageError;

    fn try_from(row: TaskRow) -> Result<Self, Self::Error> {
        Ok(Task {
            id: row.id,
            project_id: row.project_id,
            name: row.name,
            status: row.status.parse()?,
            target_step: row.target_step,
            passed_steps: row
                .passed_steps
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| StorageError::InvalidPassedSteps(row.id))?
                .unwrap_or_default(),
            metadata: row
                .metadata
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
            created_at: timestamp(row.created_at)?,
            updated_at: timestamp(row.updated_at)?,
        })
    }
}
