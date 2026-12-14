#![expect(
    dead_code,
    reason = "shared test helpers are not all used in every test file"
)]

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::iter;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use garage_common::{NewProject, NewTask, StorageConfig, Task, TaskFilter, TaskStatus};
use garage_storage::Storage;
use serde_json::Value;
use tempfile::TempDir;

pub const EXAMPLE: &str = r#"[[steps]]
name = "greeting"

[steps.claude]
prompt = "My name is {{ user_name }}. What is yours?"
model = "claude-opus-4-6"
effort = "xhigh"

[[steps]]
name = "farewell"

[steps.claude]
prompt = "OK, bye!"
"#;

pub const ESC: &[u8] = b"\x1b";

const PRELUDE: &str = r#"#!/bin/sh
dir=${0%/*}
echo $$ > "$dir/pid"
printf '%s\n' "$*" >> "$dir/runs"
read -r prompt
printf '%s\n' "$prompt" >> "$dir/prompts"
pwd -P >> "$dir/cwds"
"#;
const DB_VARS: [&str; 2] = [StorageConfig::URL_VAR, StorageConfig::MAX_CONNECTIONS_VAR];
const RUNNER_VARS: [&str; 3] = [
    "GARAGE_RUNNER_INTERVAL",
    "GARAGE_RUNNER_CONCURRENCY",
    "GARAGE_LOG_DIR",
];
const TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

pub struct Fixture {
    dir: TempDir,
    pub storage: Storage,
    pub project_id: i64,
}

impl Fixture {
    pub async fn new(script: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let program = bin.join("claude");
        fs::write(&program, format!("{PRELUDE}{script}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.path().join("garage_workflow.toml"), EXAMPLE).unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        let config = StorageConfig {
            url: sqlite_url(&dir.path().join("garage.db")),
            ..StorageConfig::default()
        };
        let storage = Storage::connect(&config).await.unwrap();
        let project = NewProject {
            name: None,
            directory: canonical(&work),
        };
        let project_id = storage.create_project(project).await.unwrap().id;
        Self {
            dir,
            storage,
            project_id,
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn root(&self) -> String {
        canonical(self.dir.path())
    }

    pub fn work_dir(&self) -> String {
        canonical(&self.path("work"))
    }

    pub fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.path(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, contents).unwrap();
        path
    }

    pub fn workflow(&self, contents: &str) {
        self.write("garage_workflow.toml", contents);
    }

    fn stub_file(&self, name: &str) -> String {
        fs::read_to_string(self.path("bin").join(name)).unwrap_or_default()
    }

    pub fn stub_has(&self, name: &str) -> bool {
        self.path("bin").join(name).exists()
    }

    pub fn started(&self) -> bool {
        self.stub_has("runs")
    }

    pub fn runs(&self) -> Vec<String> {
        self.stub_file("runs").lines().map(str::to_owned).collect()
    }

    pub fn prompts(&self) -> Vec<String> {
        self.stub_file("prompts")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub fn cwds(&self) -> Vec<String> {
        self.stub_file("cwds").lines().map(str::to_owned).collect()
    }

    pub fn stub_pid(&self) -> i32 {
        self.stub_file("pid").trim().parse().unwrap()
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_garage"));
        command
            .current_dir(self.dir.path())
            .env("PATH", path_with(&self.path("bin")));
        for var in DB_VARS {
            command.env_remove(var);
        }
        for var in RUNNER_VARS {
            command.env_remove(var);
        }
        command
    }

    pub fn spawn(&self, args: &[&str]) -> Server {
        Server::start(self.command().arg("run").args(args))
    }

    pub fn spawn_with_interval(&self, interval: u64, args: &[&str]) -> Server {
        Server::start(
            self.command()
                .arg("run")
                .args(args)
                .env("GARAGE_RUNNER_INTERVAL", interval.to_string()),
        )
    }

    pub fn spawn_with_concurrency(
        &self,
        interval: u64,
        concurrency: usize,
        args: &[&str],
    ) -> Server {
        Server::start(
            self.command()
                .arg("run")
                .args(args)
                .env("GARAGE_RUNNER_INTERVAL", interval.to_string())
                .env("GARAGE_RUNNER_CONCURRENCY", concurrency.to_string()),
        )
    }

    pub async fn run(&self, args: &[&str]) -> Output {
        self.spawn(args).finish().await
    }

    pub async fn add_project(&self, directory: &str) -> i64 {
        let project = NewProject {
            name: None,
            directory: directory.to_owned(),
        };
        self.storage.create_project(project).await.unwrap().id
    }

    pub async fn add_task(&self, task: NewTask) -> Task {
        self.storage.create_task(task).await.unwrap()
    }

    pub async fn task(&self, target_step: Option<&str>, properties: Option<Value>) -> Task {
        self.add_task(NewTask {
            project_id: self.project_id,
            target_step: target_step.map(str::to_owned),
            status: Some(TaskStatus::Active),
            properties,
            ..NewTask::default()
        })
        .await
    }

    pub async fn get(&self, id: i64) -> Task {
        let filter = TaskFilter {
            id: Some(id),
            ..TaskFilter::default()
        };
        self.storage.get_tasks(filter).await.unwrap().pop().unwrap()
    }

    pub async fn wait_for(&self, id: i64, status: TaskStatus, target_step: &str) -> Task {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let task = self.get(id).await;
            if task.status == status && task.target_step.as_deref() == Some(target_step) {
                return task;
            }
            assert!(
                Instant::now() < deadline,
                "task {id} is {} on {:?}, expected {status} on '{target_step}'",
                task.status,
                task.target_step
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

impl Fixture {
    pub async fn wait_postponed(&self, id: i64, after: DateTime<Utc>) -> Task {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let task = self.get(id).await;
            if task.next_process_at > after {
                return task;
            }
            assert!(
                Instant::now() < deadline,
                "task {id} was not postponed after {after}: {task:?}"
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    pub async fn store_properties(&self, id: i64, properties: &Value) {
        let pool = sqlx::SqlitePool::connect(&sqlite_url(&self.path("garage.db")))
            .await
            .unwrap();
        sqlx::query("UPDATE tasks SET properties = jsonb(?1) WHERE id = ?2")
            .bind(properties.to_string())
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    pub fn install(&self, name: &str, script: &str) {
        let path = self.write(&format!("bin/{name}"), &format!("#!/bin/sh\n{script}\n"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub async fn make_ready(&self, id: i64) {
        self.storage
            .postpone_task(id, Utc::now() - TimeDelta::seconds(1))
            .await
            .unwrap();
    }
}

pub fn assert_postponed(task: &Task, before: &Task) {
    let now = Utc::now();
    assert_eq!(task.status, TaskStatus::Active, "{task:?}");
    assert_eq!(task.passed_steps, before.passed_steps, "{task:?}");
    assert_eq!(task.target_step, before.target_step, "{task:?}");
    assert_eq!(task.properties, before.properties, "{task:?}");
    assert_eq!(task.updated_at, before.updated_at, "{task:?}");
    assert!(
        task.next_process_at > now + TimeDelta::seconds(25)
            && task.next_process_at <= now + TimeDelta::seconds(31),
        "next_process_at {} is not about {now} + 30 seconds",
        task.next_process_at
    );
}

pub struct Server {
    child: Option<Child>,
}

impl Server {
    pub fn start(command: &mut Command) -> Self {
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self { child: Some(child) }
    }

    #[expect(
        unsafe_code,
        reason = "libc::kill requires unsafe to send a signal to a process"
    )]
    pub fn signal(&self, signal: libc::c_int) {
        let pid = self.child.as_ref().unwrap().id() as libc::pid_t;
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    pub fn type_keys(&mut self, keys: &[u8]) {
        let stdin = self.child.as_mut().unwrap().stdin.as_mut().unwrap();
        stdin.write_all(keys).unwrap();
        stdin.flush().unwrap();
    }

    pub fn is_running(&mut self) -> bool {
        self.child.as_mut().unwrap().try_wait().unwrap().is_none()
    }

    pub async fn finish(mut self) -> Output {
        let deadline = Instant::now() + TIMEOUT;
        while self.is_running() {
            assert!(Instant::now() < deadline, "server did not exit in time");
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        self.child.take().unwrap().wait_with_output().unwrap()
    }

    pub async fn stop(self) -> Output {
        self.signal(libc::SIGTERM);
        let output = self.finish().await;
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        output
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn sqlite_url(path: &Path) -> String {
    format!("sqlite://{}", path.display())
}

fn canonical(path: &Path) -> String {
    path.canonicalize()
        .unwrap()
        .into_os_string()
        .into_string()
        .unwrap()
}

fn path_with(dir: &Path) -> OsString {
    let original = env::var_os("PATH").unwrap_or_default();
    env::join_paths(iter::once(dir.to_path_buf()).chain(env::split_paths(&original))).unwrap()
}

pub async fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "condition not met in time");
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[expect(
    unsafe_code,
    reason = "libc::kill with signal 0 is the standard way to check if a process exists"
)]
pub fn is_running(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

pub fn fails(output: &Output, code: i32) -> String {
    let stderr = stderr(output);
    assert_eq!(output.status.code(), Some(code), "{stderr}");
    assert!(output.stdout.is_empty(), "{}", stdout(output));
    assert_ne!(stderr, "");
    stderr
}

pub fn strip_ansi(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            for ch in chars.by_ref() {
                if ch.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            result.push(ch);
        }
    }
    result
}

pub fn strip_timestamps(text: &str) -> String {
    let plain = strip_ansi(text);
    let mut result: String = plain
        .lines()
        .map(|line| {
            line.find("Z ")
                .filter(|_| line.starts_with("20"))
                .map_or(line, |pos| &line[pos + 2..])
        })
        .collect::<Vec<_>>()
        .join("\n");
    if plain.ends_with('\n') {
        result.push('\n');
    }
    result
}

pub fn run_cli(dir: &Path, vars: &[(&str, &str)], args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_garage"));
    command.current_dir(dir).args(args);
    for var in DB_VARS {
        command.env_remove(var);
    }
    for var in RUNNER_VARS {
        command.env_remove(var);
    }
    command.envs(vars.iter().copied());
    command.output().unwrap()
}

pub fn succeeds(output: &Output) -> Value {
    let stdout_text = stdout(output);
    let stderr_text = stderr(output);
    assert_eq!(output.status.code(), Some(0), "{stderr_text}");
    assert!(stderr_text.is_empty(), "{stderr_text}");
    assert!(stdout_text.ends_with('\n'), "{stdout_text:?}");
    assert_eq!(stdout_text.lines().count(), 1, "{stdout_text:?}");
    serde_json::from_str(&stdout_text).unwrap()
}
