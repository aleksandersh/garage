use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use garage_common::{
    AgentPropertyError, GitPropertyError, NamedEnum, NewProject, NewTask, ParseTaskStatusError,
    Project, ProjectFilter, PropertyKey, RESERVED_PROPERTY, SetPropertyError, StorageConfig, Task,
    TaskFilter, TaskProperty, TaskStatus, TaskUpdate, check_agent_properties, check_git_property,
    has_reserved_property, resolve_git_property, set_properties,
};
use serde_json::Value;
use sqlx::error::ErrorKind;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
};
use sqlx::{AssertSqlSafe, Connection};

const SCHEMA_VERSION: i64 = 4;

const SCHEMA: [&str; 3] = [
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
        updated_at INTEGER NOT NULL,
        next_process_at INTEGER
    )",
    "CREATE INDEX idx_tasks_project_id ON tasks(project_id)",
];

macro_rules! project_columns {
    () => {
        "id, name, directory, created_at"
    };
}

macro_rules! task_columns {
    () => {
        "id, project_id, name, status, target_step, json(passed_steps) AS passed_steps, \
         json(properties) AS properties, created_at, updated_at, \
         COALESCE(next_process_at, created_at) AS next_process_at"
    };
}

#[derive(Debug, PartialEq, Eq)]
pub struct StepResultUpdate {
    pub status: TaskStatus,
    pub passed_steps: Vec<String>,
    pub properties: Option<Value>,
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
    #[error("properties of task {0} are not a JSON object")]
    PropertiesNotObject(i64),
    #[error("property '{key}' of task {id} is not a JSON object")]
    PropertyNotObject { id: i64, key: String },
    #[error("property '{RESERVED_PROPERTY}' is reserved for Garage")]
    ReservedProperty,
    #[error(transparent)]
    GitProperty(#[from] GitPropertyError),
    #[error(transparent)]
    AgentProperty(#[from] AgentPropertyError),
    #[error("stored passed steps of task {0} are not a JSON array of strings")]
    InvalidPassedSteps(i64),
    #[error("stored properties of task {id} are not valid JSON")]
    InvalidProperties {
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
        let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;

        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut *tx)
            .await?;
        if version >= SCHEMA_VERSION {
            return Ok(());
        }

        for statement in SCHEMA {
            sqlx::query(statement).execute(&mut *tx).await?;
        }
        sqlx::query(AssertSqlSafe(format!(
            "PRAGMA user_version = {SCHEMA_VERSION}"
        )))
        .execute(&mut *tx)
        .await?;
        tx.commit().await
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
        check_properties(task.properties.as_ref())?;
        let mut conn = self.pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        let result = create_task_inner(&mut conn, task).await;
        finish_transaction(&mut conn, result).await
    }

    pub async fn get_tasks(&self, filter: TaskFilter) -> Result<Vec<Task>, StorageError> {
        let rows: Vec<TaskRow> = sqlx::query_as(concat!(
            "SELECT ",
            task_columns!(),
            " FROM tasks
             WHERE (?1 IS NULL OR project_id = ?1)
               AND (?2 IS NULL OR id = ?2)
               AND (?3 IS NULL OR status = ?3)
               AND (?4 IS NULL OR COALESCE(next_process_at, created_at) <= ?4)
             ORDER BY id"
        ))
        .bind(filter.project_id)
        .bind(filter.id)
        .bind(filter.status.map(TaskStatus::as_str))
        .bind(filter.ready_at.map(|at| at.timestamp()))
        .fetch_all(&self.pool)
        .await?;

        let mut tasks = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row.id;
            match Task::try_from(row) {
                Ok(task) => tasks.push(task),
                Err(err) => tracing::warn!(task_id = id, "task {id}: {err}"),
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
        check_properties(update.properties.as_ref())?;
        if update.is_empty() {
            return self.get_task(update.id).await;
        }
        let mut conn = self.pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        let result = update_task_inner(&mut conn, update).await;
        finish_transaction(&mut conn, result).await
    }

    pub async fn save_step_result(
        &self,
        id: i64,
        decide: impl FnOnce(&Task, &str) -> Option<StepResultUpdate>,
    ) -> Result<SaveStepResult, StorageError> {
        let mut conn = self.pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        let result = save_step_result_inner(&mut conn, id, decide).await;
        finish_transaction(&mut conn, result).await
    }

    pub async fn postpone_task(&self, id: i64, until: DateTime<Utc>) -> Result<Task, StorageError> {
        let row: Option<TaskRow> = sqlx::query_as(concat!(
            "UPDATE tasks SET next_process_at = ?1 WHERE id = ?2 RETURNING ",
            task_columns!()
        ))
        .bind(until.timestamp())
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        row.ok_or(StorageError::TaskNotFound(id))?.try_into()
    }

    pub async fn set_task_property(&self, property: TaskProperty) -> Result<Task, StorageError> {
        if property.key.is_reserved() {
            return Err(StorageError::ReservedProperty);
        }
        let mut conn = self.pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        let result = set_task_property_inner(&mut conn, property).await;
        finish_transaction(&mut conn, result).await
    }

    pub async fn schema_version(&self) -> Result<i64, StorageError> {
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&self.pool)
            .await?;
        Ok(version)
    }
}

async fn finish_transaction<T>(
    conn: &mut SqliteConnection,
    result: Result<T, StorageError>,
) -> Result<T, StorageError> {
    if result.is_ok() {
        sqlx::query("COMMIT").execute(&mut *conn).await?;
    } else {
        let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
    }
    result
}

async fn select_task(conn: &mut SqliteConnection, id: i64) -> Result<Task, StorageError> {
    let row: Option<TaskRow> = sqlx::query_as(concat!(
        "SELECT ",
        task_columns!(),
        " FROM tasks WHERE id = ?1"
    ))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;

    row.ok_or(StorageError::TaskNotFound(id))?.try_into()
}

async fn save_step_result_inner(
    conn: &mut SqliteConnection,
    id: i64,
    decide: impl FnOnce(&Task, &str) -> Option<StepResultUpdate>,
) -> Result<SaveStepResult, StorageError> {
    let task = select_task(conn, id).await?;

    if task.status != TaskStatus::Active {
        return Ok(SaveStepResult::Unchanged(task));
    }

    let directory = select_project_directory(conn, task.project_id).await?;
    let Some(update) = decide(&task, &directory) else {
        return Ok(SaveStepResult::Unchanged(task));
    };

    let row: TaskRow = sqlx::query_as(concat!(
        "UPDATE tasks SET
            status = ?1,
            passed_steps = jsonb(?2),
            properties = CASE WHEN ?3 IS NULL THEN properties ELSE jsonb(?3) END,
            updated_at = ?4
         WHERE id = ?5
         RETURNING ",
        task_columns!()
    ))
    .bind(update.status.as_str())
    .bind(Value::from(update.passed_steps).to_string())
    .bind(update.properties.map(|properties| properties.to_string()))
    .bind(now())
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;

    Ok(SaveStepResult::Saved(row.try_into()?))
}

async fn set_task_property_inner(
    conn: &mut SqliteConnection,
    property: TaskProperty,
) -> Result<Task, StorageError> {
    let id = property.task_id;
    let task = select_task(conn, id).await?;
    let directory = select_project_directory(conn, task.project_id).await?;
    let properties = with_property(
        id,
        task.properties,
        &property.key,
        property.value,
        &directory,
    )?;

    let row: TaskRow = sqlx::query_as(concat!(
        "UPDATE tasks SET
            properties = jsonb(?1),
            updated_at = ?2
         WHERE id = ?3
         RETURNING ",
        task_columns!()
    ))
    .bind(properties.to_string())
    .bind(now())
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;

    row.try_into()
}

fn with_property(
    id: i64,
    properties: Option<Value>,
    key: &PropertyKey,
    value: Value,
    project_directory: &str,
) -> Result<Value, StorageError> {
    set_properties(properties, [(key, value)], project_directory).map_err(|err| match err {
        SetPropertyError::PropertiesNotObject => StorageError::PropertiesNotObject(id),
        SetPropertyError::PropertyNotObject(key) => StorageError::PropertyNotObject { id, key },
        SetPropertyError::Git(err) => StorageError::GitProperty(err),
        SetPropertyError::Agent(err) => StorageError::AgentProperty(err),
    })
}

fn check_properties(properties: Option<&Value>) -> Result<(), StorageError> {
    let Some(properties) = properties else {
        return Ok(());
    };
    if has_reserved_property(properties) {
        return Err(StorageError::ReservedProperty);
    }
    check_git_property(properties)?;
    check_agent_properties(properties)?;
    Ok(())
}

async fn select_project_directory(
    conn: &mut SqliteConnection,
    project_id: i64,
) -> Result<String, StorageError> {
    sqlx::query_scalar("SELECT directory FROM projects WHERE id = ?1")
        .bind(project_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(StorageError::ProjectNotFound(project_id))
}

async fn resolved_properties(
    conn: &mut SqliteConnection,
    properties: Option<Value>,
    project_id: i64,
) -> Result<Option<String>, StorageError> {
    let Some(mut properties) = properties else {
        return Ok(None);
    };
    let directory = select_project_directory(conn, project_id).await?;
    resolve_git_property(&mut properties, &directory);
    Ok(Some(properties.to_string()))
}

async fn create_task_inner(
    conn: &mut SqliteConnection,
    task: NewTask,
) -> Result<Task, StorageError> {
    let properties = resolved_properties(conn, task.properties, task.project_id).await?;
    let now = now();
    let row: TaskRow = sqlx::query_as(concat!(
        "INSERT INTO tasks (
            project_id, name, status, target_step, passed_steps, properties, created_at,
            updated_at, next_process_at
         )
         VALUES (?, ?, ?, ?, jsonb('[]'), jsonb(?), ?, ?, ?)
         RETURNING ",
        task_columns!()
    ))
    .bind(task.project_id)
    .bind(task.name)
    .bind(task.status.unwrap_or_default().as_str())
    .bind(task.target_step)
    .bind(properties)
    .bind(now)
    .bind(now)
    .bind(now)
    .fetch_one(&mut *conn)
    .await
    .map_err(|err| project_error(err, task.project_id))?;

    row.try_into()
}

async fn update_task_inner(
    conn: &mut SqliteConnection,
    update: TaskUpdate,
) -> Result<Task, StorageError> {
    let id = update.id;
    let project_id = update.project_id;
    let properties = match update.properties {
        None => None,
        Some(properties) => {
            let target_project = match project_id {
                Some(project_id) => project_id,
                None => select_task(conn, id).await?.project_id,
            };
            resolved_properties(conn, Some(properties), target_project).await?
        }
    };
    let row: Option<TaskRow> = sqlx::query_as(concat!(
        "UPDATE tasks SET
            project_id = COALESCE(?1, project_id),
            name = COALESCE(?2, name),
            target_step = COALESCE(?3, target_step),
            passed_steps = COALESCE(jsonb(?4), passed_steps),
            status = COALESCE(?5, status),
            properties = COALESCE(jsonb(?6), properties),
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
    .bind(properties)
    .bind(now())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|err| match project_id {
        Some(project_id) => project_error(err, project_id),
        None => err.into(),
    })?;

    row.ok_or(StorageError::TaskNotFound(id))?.try_into()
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
    properties: Option<String>,
    created_at: i64,
    updated_at: i64,
    next_process_at: i64,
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
        let properties: Option<Value> = row
            .properties
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|source| StorageError::InvalidProperties { id, source })?;

        Ok(Self {
            id,
            project_id: row.project_id,
            name: row.name,
            status,
            target_step: row.target_step,
            passed_steps,
            properties,
            created_at: timestamp(row.created_at)?,
            updated_at: timestamp(row.updated_at)?,
            next_process_at: timestamp(row.next_process_at)?,
        })
    }
}
