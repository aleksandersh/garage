use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use garage_common::{
    NamedEnum, NewProject, NewTask, ParseTaskStatusError, Project, ProjectFilter, StorageConfig,
    Task, TaskFilter, TaskProperty, TaskStatus, TaskUpdate,
};
use serde_json::Value;
use sqlx::Acquire;
use sqlx::error::ErrorKind;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
};

const SCHEMA: [&str; 3] = [
    "CREATE TABLE IF NOT EXISTS projects (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT,
        directory TEXT NOT NULL,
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

struct AddedColumn {
    table: &'static str,
    column: &'static str,
    statement: &'static str,
}

const ADDED_COLUMNS: [AddedColumn; 2] = [
    AddedColumn {
        table: "projects",
        column: "directory",
        statement: "ALTER TABLE projects ADD COLUMN directory TEXT",
    },
    AddedColumn {
        table: "tasks",
        column: "passed_steps",
        statement: "ALTER TABLE tasks ADD COLUMN passed_steps JSONB",
    },
];

struct RenamedColumn {
    table: &'static str,
    old_column: &'static str,
    statement: &'static str,
}

const RENAMED_COLUMNS: [RenamedColumn; 2] = [
    RenamedColumn {
        table: "tasks",
        old_column: "stage",
        statement: "ALTER TABLE tasks RENAME COLUMN stage TO step",
    },
    RenamedColumn {
        table: "tasks",
        old_column: "step",
        statement: "ALTER TABLE tasks RENAME COLUMN step TO target_step",
    },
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

#[derive(Debug, PartialEq, Eq)]
pub struct StepResultUpdate {
    pub status: TaskStatus,
    pub passed_steps: Vec<String>,
}

#[derive(Debug)]
pub enum SaveStepResult {
    Saved(Task),
    Unchanged(Task),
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
    #[error("stored task {id} has an invalid status")]
    InvalidStatus {
        id: i64,
        #[source]
        source: ParseTaskStatusError,
    },
    #[error("metadata of task {0} is not a JSON object")]
    MetadataNotObject(i64),
    #[error("stored passed steps of task {0} are not a JSON array of strings")]
    InvalidPassedSteps(i64),
    #[error("stored metadata of task {id} is not valid JSON")]
    InvalidMetadata {
        id: i64,
        #[source]
        source: serde_json::Error,
    },
    #[error("stored timestamp {0} is out of range")]
    InvalidTimestamp(i64),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

#[derive(Debug)]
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
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(30));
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
        let mut conn = self.pool.acquire().await?;

        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut *conn)
            .await?;

        if version < 1 {
            let mut tx = conn.begin().await?;
            for statement in SCHEMA {
                sqlx::query(statement).execute(&mut *tx).await?;
            }
            for col in &ADDED_COLUMNS {
                if !column_exists(&mut tx, col.table, col.column).await? {
                    sqlx::query(col.statement).execute(&mut *tx).await?;
                }
            }
            for col in &RENAMED_COLUMNS {
                if column_exists(&mut tx, col.table, col.old_column).await? {
                    sqlx::query(col.statement).execute(&mut *tx).await?;
                }
            }
            sqlx::query("PRAGMA user_version = 1")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }

        if version < 2 {
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *conn)
                .await?;
            let mut tx = conn.begin().await?;
            for statement in [
                "CREATE TABLE IF NOT EXISTS projects_new (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT,
                    directory TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                )",
                "INSERT OR IGNORE INTO projects_new (id, name, directory, created_at)
                    SELECT id, name, directory, created_at FROM projects",
                "DROP TABLE projects",
                "ALTER TABLE projects_new RENAME TO projects",
                "PRAGMA user_version = 2",
            ] {
                sqlx::query(statement).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut *conn)
                .await?;
        }

        Ok(())
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    pub async fn create_project(&self, project: NewProject) -> Result<Project, StorageError> {
        let row: ProjectRow = sqlx::query_as(concat!(
            "INSERT INTO projects (name, directory, created_at) VALUES (?, ?, ?)
             RETURNING ",
            project_columns!()
        ))
        .bind(project.name)
        .bind(&project.directory)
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

    pub async fn get_project(&self, id: i64) -> Result<Project, StorageError> {
        self.get_projects(ProjectFilter { id: Some(id) })
            .await?
            .pop()
            .ok_or(StorageError::ProjectNotFound(id))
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

        let mut tasks = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row.id;
            match Task::try_from(row) {
                Ok(task) => tasks.push(task),
                Err(err) => tracing::warn!(task_id = id, "{err}"),
            }
        }
        Ok(tasks)
    }

    pub async fn get_task(&self, id: i64) -> Result<Task, StorageError> {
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

    pub async fn save_step_result(
        &self,
        id: i64,
        decide: impl FnOnce(&Task) -> Option<StepResultUpdate>,
    ) -> Result<SaveStepResult, StorageError> {
        let mut conn = self.pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;

        let result = save_step_result_inner(&mut conn, id, decide).await;

        if result.is_ok() {
            sqlx::query("COMMIT").execute(&mut *conn).await?;
        } else {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        }

        result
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

        if let Some(row) = row {
            row.try_into()
        } else {
            self.get_task(id).await?;
            Err(StorageError::MetadataNotObject(id))
        }
    }

    pub async fn schema_version(&self) -> Result<i64, StorageError> {
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&self.pool)
            .await?;
        Ok(version)
    }
}

async fn save_step_result_inner(
    conn: &mut SqliteConnection,
    id: i64,
    decide: impl FnOnce(&Task) -> Option<StepResultUpdate>,
) -> Result<SaveStepResult, StorageError> {
    let row: Option<TaskRow> = sqlx::query_as(concat!(
        "SELECT ",
        task_columns!(),
        " FROM tasks WHERE id = ?1"
    ))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;

    let task: Task = row.ok_or(StorageError::TaskNotFound(id))?.try_into()?;

    if task.status != TaskStatus::Active {
        return Ok(SaveStepResult::Unchanged(task));
    }

    let Some(update) = decide(&task) else {
        return Ok(SaveStepResult::Unchanged(task));
    };

    let row: TaskRow = sqlx::query_as(concat!(
        "UPDATE tasks SET
            status = ?1,
            passed_steps = jsonb(?2),
            updated_at = ?3
         WHERE id = ?4
         RETURNING ",
        task_columns!()
    ))
    .bind(update.status.as_str())
    .bind(Value::from(update.passed_steps).to_string())
    .bind(now())
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;

    Ok(SaveStepResult::Saved(row.try_into()?))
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

fn parse_passed_steps(raw: Option<&str>, task_id: i64) -> Result<Vec<String>, StorageError> {
    raw.map(|s| serde_json::from_str(s).map_err(|_| StorageError::InvalidPassedSteps(task_id)))
        .transpose()
        .map(Option::unwrap_or_default)
}

#[derive(sqlx::FromRow)]
struct ProjectRow {
    id: i64,
    name: Option<String>,
    directory: String,
    created_at: i64,
}

impl TryFrom<ProjectRow> for Project {
    type Error = StorageError;

    fn try_from(row: ProjectRow) -> Result<Self, Self::Error> {
        Ok(Self {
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
        let id = row.id;
        let status: TaskStatus = row
            .status
            .parse()
            .map_err(|source| StorageError::InvalidStatus { id, source })?;
        let passed_steps = parse_passed_steps(row.passed_steps.as_deref(), id)?;
        let metadata: Option<Value> = row
            .metadata
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|source| StorageError::InvalidMetadata { id, source })?;

        Ok(Self {
            id,
            project_id: row.project_id,
            name: row.name,
            status,
            target_step: row.target_step,
            passed_steps,
            metadata,
            created_at: timestamp(row.created_at)?,
            updated_at: timestamp(row.updated_at)?,
        })
    }
}
