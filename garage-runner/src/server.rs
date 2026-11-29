use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::{self, Arc};
use std::time::Duration;

use anyhow::{Context, anyhow};
use chrono::{TimeDelta, Utc};
use garage_common::{ProjectFilter, RESERVED_PROPERTY, Task, TaskFilter, TaskStatus};
use garage_executor::{Executor, ExitStatus, Output, Request};
use garage_storage::{SaveStepResult, StepResultUpdate, Storage, StorageError};
use garage_workflow::{Step, Workflow};
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior};
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::pool::{ReloadResult, Shutdown, StopRequester, Worker};
use crate::properties::TaskProperties;
use crate::queues::{QueueLocks, Queues};

const MAX_ATTEMPTS: u32 = 5;
const POSTPONEMENT: TimeDelta = TimeDelta::seconds(30);

fn task_label(id: i64, name: Option<&str>) -> String {
    match name {
        Some(name) => format!("task {id} '{name}'"),
        None => format!("task {id}"),
    }
}

pub struct Server {
    workflow: sync::Mutex<Arc<Workflow>>,
    workflow_path: PathBuf,
    storage: Storage,
    templates: Templates,
    queues: Queues,
    output: Mutex<()>,
    open_runs: sync::Mutex<HashSet<i64>>,
    running_steps: sync::Mutex<HashMap<i64, RunningStep>>,
}

pub struct Job {
    task: Task,
    step: String,
    target: String,
    start: anyhow::Result<Start>,
}

struct Start {
    request: Request,
    locks: QueueLocks,
}

struct RunningStep {
    name: String,
    _locks: Option<QueueLocks>,
}

struct Rendered {
    request: Request,
    queues: BTreeSet<String>,
}

enum SaveOutcome {
    RunEnded,
    RunContinues,
    NotSaved,
}

impl Server {
    pub fn new(workflow: Workflow, workflow_path: PathBuf, storage: Storage) -> Self {
        Self {
            workflow: sync::Mutex::new(Arc::new(workflow)),
            workflow_path,
            storage,
            templates: Templates::new(),
            queues: Queues::default(),
            output: Mutex::new(()),
            open_runs: sync::Mutex::new(HashSet::new()),
            running_steps: sync::Mutex::new(HashMap::new()),
        }
    }

    pub async fn close(&self) {
        self.storage.close().await;
    }

    async fn find_jobs(&self, running: &HashSet<i64>, limit: usize) -> anyhow::Result<Vec<Job>> {
        let workflow = Arc::clone(&self.workflow.lock().expect("workflow lock"));
        let ready = TaskFilter {
            status: Some(TaskStatus::Active),
            ready_at: Some(Utc::now()),
            ..TaskFilter::default()
        };
        let candidates: Vec<(Task, &Step)> = self
            .storage
            .get_tasks(ready)
            .await?
            .into_iter()
            .filter(|task| !running.contains(&task.id))
            .filter_map(|task| {
                let target = workflow.step(task.target_step.as_deref()?)?;
                Some((task, target))
            })
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let directories: HashMap<i64, String> = self
            .storage
            .get_projects(ProjectFilter::default())
            .await?
            .into_iter()
            .map(|project| (project.id, project.directory))
            .collect();
        let mut jobs = Vec::new();
        for (task, target) in candidates {
            if jobs.len() >= limit {
                break;
            }
            let dir = directories
                .get(&task.project_id)
                .ok_or(StorageError::ProjectNotFound(task.project_id))
                .map(PathBuf::from)?;
            if let Some(job) = self.prepare(task, target, &workflow, dir).await {
                jobs.push(job);
            }
        }
        Ok(jobs)
    }

    async fn prepare(
        &self,
        task: Task,
        target: &Step,
        workflow: &Workflow,
        dir: PathBuf,
    ) -> Option<Job> {
        let step = workflow
            .dependencies(target)
            .into_iter()
            .find(|dependency| {
                !task
                    .passed_steps
                    .iter()
                    .any(|passed| passed == dependency.name())
            })
            .unwrap_or(target);
        let start = match self.templates.render_step(&task, step, dir, workflow) {
            Ok(Rendered { request, queues }) => {
                let locks = if is_directory(&request.dir) {
                    self.queues.try_lock(queues)
                } else {
                    None
                };
                let Some(locks) = locks else {
                    self.postpone(&task).await;
                    return None;
                };
                Ok(Start { request, locks })
            }
            Err(err) => Err(err),
        };
        Some(Job {
            step: step.name().to_owned(),
            target: target.name().to_owned(),
            task,
            start,
        })
    }

    async fn postpone(&self, task: &Task) {
        let until = Utc::now() + POSTPONEMENT;
        if let Err(err) = self.storage.postpone_task(task.id, until).await {
            error!(
                "{}: failed to postpone: {}",
                task_label(task.id, task.name.as_deref()),
                garage_common::format_error(&err)
            );
        }
    }

    async fn execute(
        &self,
        label: &str,
        step_name: &str,
        request: Request,
        mut shutdown: Shutdown,
    ) -> Outcome {
        let executor = Executor::new(request);
        let cancel = executor.cancel_handle();
        let mut execution = pin!(executor.run());
        let result = loop {
            tokio::select! {
                biased;
                result = &mut execution => break result,
                signal = shutdown.cancelled() => {
                    cancel.send(signal);
                }
            }
        };
        match result {
            Ok(output) => {
                if let Err(err) = self.print_output(label, step_name, &output).await {
                    error!("{label}: failed to print claude output: {err}");
                }
                if shutdown.is_cancelled() {
                    Outcome::Interrupted
                } else {
                    Outcome::Exited(output.status)
                }
            }
            Err(err) => Outcome::Failed(err.into()),
        }
    }

    async fn print_output(&self, label: &str, step_name: &str, output: &Output) -> io::Result<()> {
        if output.stdout.is_empty() && output.stderr.is_empty() {
            return Ok(());
        }
        let _printing = self.output.lock().await;
        info!("{label}: step '{step_name}' claude output");
        let mut stdout = tokio::io::stdout();
        stdout.write_all(&output.stdout).await?;
        stdout.flush().await?;
        let mut stderr = tokio::io::stderr();
        stderr.write_all(&output.stderr).await?;
        stderr.flush().await
    }

    async fn save_with_retry(
        &self,
        task: &Task,
        step: &str,
        outcome: &Outcome,
        stopper: &StopRequester,
    ) -> SaveOutcome {
        let fallback_label = task_label(task.id, task.name.as_deref());
        let mut delay = Duration::from_millis(100);
        for attempt in 1..=MAX_ATTEMPTS {
            let result = self
                .storage
                .save_step_result(task.id, |fresh| {
                    if matches!(outcome, Outcome::Interrupted) {
                        return None;
                    }
                    let target = fresh.target_step.as_deref().unwrap_or("");
                    Some(next_state(&fresh.passed_steps, step, target, outcome))
                })
                .await;
            match result {
                Ok(SaveStepResult::Saved(saved)) => {
                    let label = task_label(task.id, saved.name.as_deref());
                    info!("{label}: step '{step}' finished: {outcome}");
                    match saved.status {
                        TaskStatus::Finished => {
                            let target = saved.target_step.as_deref().unwrap_or("");
                            info!("{label}: finished, now FINISHED: target step '{target}' passed");
                        }
                        TaskStatus::Draft => {
                            info!("{label}: finished, now DRAFT: step '{step}' failed");
                        }
                        _ => return SaveOutcome::RunContinues,
                    }
                    return SaveOutcome::RunEnded;
                }
                Ok(SaveStepResult::Unchanged(fresh)) => {
                    let label = task_label(task.id, fresh.name.as_deref());
                    info!("{label}: step '{step}' finished: {outcome}");
                    if fresh.status == TaskStatus::Active {
                        info!("{label}: stopped, still ACTIVE: step '{step}' interrupted");
                    } else {
                        info!(
                            "{label}: finished, now {}: status changed during step '{step}'",
                            fresh.status
                        );
                    }
                    return SaveOutcome::RunEnded;
                }
                Err(err) => {
                    let step_finished =
                        format!("{fallback_label}: step '{step}' finished: {outcome}");
                    if attempt < MAX_ATTEMPTS {
                        warn!(
                            "{step_finished}, failed to save (attempt {attempt}/{MAX_ATTEMPTS}): {}",
                            garage_common::format_error(&err)
                        );
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(5));
                    } else {
                        error!(
                            "{step_finished}, failed to save the result after {MAX_ATTEMPTS} attempts: {}",
                            garage_common::format_error(&err)
                        );
                        error!(
                            "server stopping: failed to save the result of {}: {}",
                            fallback_label,
                            garage_common::format_error(&err)
                        );
                        stopper.request_stop();
                    }
                }
            }
        }
        SaveOutcome::NotSaved
    }

    async fn draft_crashed(&self, id: i64, stopper: &StopRequester) {
        let running = self
            .running_steps
            .lock()
            .expect("running_steps lock")
            .remove(&id);
        let step_name = running.as_ref().map(|running| &running.name);
        self.open_runs.lock().expect("open_runs lock").remove(&id);
        match self
            .storage
            .save_step_result(id, |fresh| {
                Some(StepResultUpdate {
                    status: TaskStatus::Draft,
                    passed_steps: fresh.passed_steps.clone(),
                })
            })
            .await
        {
            Ok(SaveStepResult::Saved(saved)) => {
                let label = task_label(id, saved.name.as_deref());
                if let Some(step) = step_name {
                    info!("{label}: step '{step}' crashed");
                    info!("{label}: finished, now DRAFT: step '{step}' crashed");
                } else {
                    info!("{label}: crashed, now DRAFT");
                }
            }
            Ok(SaveStepResult::Unchanged(task)) => {
                let label = task_label(id, task.name.as_deref());
                if let Some(step) = step_name {
                    info!("{label}: step '{step}' crashed");
                    info!(
                        "{label}: finished, now {}: status changed during step '{step}'",
                        task.status
                    );
                } else {
                    warn!("{label}: crashed, task changed during the run, leaving it as is");
                }
            }
            Err(err) => {
                error!(
                    "task {id}: crashed, failed to read the task: {}",
                    garage_common::format_error(&err)
                );
                error!(
                    "server stopping: failed to save the result of {}: {}",
                    task_label(id, None),
                    garage_common::format_error(&err)
                );
                stopper.request_stop();
            }
        }
    }
}

impl Worker for Server {
    type Id = i64;
    type Job = Job;

    fn job_id(job: &Job) -> i64 {
        job.task.id
    }

    async fn next_jobs(&self, running: &HashSet<i64>, limit: usize) -> Vec<Job> {
        self.find_jobs(running, limit).await.unwrap_or_else(|err| {
            error!(
                "failed to read tasks: {}",
                garage_common::format_error(err.as_ref())
            );
            Vec::new()
        })
    }

    async fn run_job(&self, job: Job, shutdown: Shutdown) {
        let Job {
            task,
            step,
            target,
            start,
        } = job;
        let label = task_label(task.id, task.name.as_deref());
        let (request, locks) = match start {
            Ok(Start { request, locks }) => (Ok(request), Some(locks)),
            Err(err) => (Err(err), None),
        };
        self.running_steps
            .lock()
            .expect("running_steps lock")
            .insert(
                task.id,
                RunningStep {
                    name: step.clone(),
                    _locks: locks,
                },
            );
        let first_step = self
            .open_runs
            .lock()
            .expect("open_runs lock")
            .insert(task.id);
        if first_step {
            info!("{label}: started, target step '{target}'");
        }
        info!("{label}: step '{step}' started");
        let stop = shutdown.stop_requester();
        let outcome = match request {
            Ok(request) => self.execute(&label, &step, request, shutdown).await,
            Err(err) => Outcome::Failed(err),
        };
        let save_outcome = self.save_with_retry(&task, &step, &outcome, &stop).await;
        if matches!(save_outcome, SaveOutcome::RunEnded) {
            self.open_runs
                .lock()
                .expect("open_runs lock")
                .remove(&task.id);
        }
        self.running_steps
            .lock()
            .expect("running_steps lock")
            .remove(&task.id);
    }

    async fn job_crashed(&self, id: i64, stop: StopRequester) {
        self.draft_crashed(id, &stop).await;
    }

    fn reload(&self) -> ReloadResult {
        match Workflow::load(&self.workflow_path) {
            Ok(new) => {
                *self.workflow.lock().expect("workflow lock") = Arc::new(new);
                info!("workflow '{}' loaded", self.workflow_path.display());
                ReloadResult::Applied
            }
            Err(err) => {
                error!("{}", garage_common::format_error(&err));
                ReloadResult::Failed
            }
        }
    }
}

fn is_directory(dir: &Path) -> bool {
    fs::metadata(dir).is_ok_and(|metadata| metadata.is_dir())
}

struct Templates(Environment<'static>);

impl Templates {
    fn new() -> Self {
        let mut environment = Environment::new();
        environment.set_undefined_behavior(UndefinedBehavior::Strict);
        Self(environment)
    }

    fn render(
        &self,
        template: &str,
        task: &Task,
        properties: &Map<String, Value>,
    ) -> Result<String, minijinja::Error> {
        let mut variables = properties.clone();
        variables.insert(
            RESERVED_PROPERTY.to_owned(),
            json!({"task_id": task.id, "project_id": task.project_id}),
        );
        self.0.render_str(template, Serde(variables))
    }

    fn render_step(
        &self,
        task: &Task,
        step: &Step,
        dir: PathBuf,
        workflow: &Workflow,
    ) -> anyhow::Result<Rendered> {
        let properties = TaskProperties::parse(task.properties.as_ref(), workflow)?;
        let prompt = self
            .render(step.prompt(), task, &properties.variables)
            .context("failed to render prompt")?;
        let mut queues = BTreeSet::new();
        for queue in step.queues() {
            let name = self
                .render(queue, task, &properties.variables)
                .with_context(|| {
                    format!("failed to render queue '{queue}' of step '{}'", step.name())
                })?;
            if name.trim().is_empty() {
                return Err(anyhow!(
                    "queue '{queue}' of step '{}' renders to a blank name",
                    step.name()
                ));
            }
            queues.insert(name);
        }
        Ok(Rendered {
            request: Request {
                prompt,
                model: properties.model_for(step.name(), step.model()).clone(),
                effort: properties.effort_for(step.name(), step.effort()),
                dir,
                worktree: properties.worktree,
            },
            queues,
        })
    }
}

#[derive(Debug)]
enum Outcome {
    Exited(ExitStatus),
    Interrupted,
    Failed(anyhow::Error),
}

impl Outcome {
    fn succeeded(&self) -> bool {
        matches!(self, Self::Exited(ExitStatus::Code(0)))
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exited(ExitStatus::Code(0)) => f.write_str("success"),
            Self::Exited(ExitStatus::Code(code)) => write!(f, "exit code {code}"),
            Self::Exited(ExitStatus::Signal(signal)) => write!(f, "signal {signal}"),
            Self::Exited(ExitStatus::Unknown) => f.write_str("unknown exit status"),
            Self::Interrupted => f.write_str("interrupted"),
            Self::Failed(err) => f.write_str(&garage_common::format_error(err.as_ref())),
        }
    }
}

fn next_state(
    passed_steps: &[String],
    step_name: &str,
    target_step: &str,
    outcome: &Outcome,
) -> StepResultUpdate {
    let mut passed_steps = passed_steps.to_vec();
    if !outcome.succeeded() {
        return StepResultUpdate {
            status: TaskStatus::Draft,
            passed_steps,
        };
    }
    if !passed_steps.iter().any(|s| s == step_name) {
        passed_steps.push(step_name.to_owned());
    }
    let status = if step_name == target_step {
        TaskStatus::Finished
    } else {
        TaskStatus::Active
    };
    StepResultUpdate {
        status,
        passed_steps,
    }
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;

    use super::*;

    fn render(template: &str, properties: Option<Value>) -> Result<String, minijinja::Error> {
        render_with_defaults(template, properties, "")
    }

    fn render_with_defaults(
        template: &str,
        properties: Option<Value>,
        defaults: &str,
    ) -> Result<String, minijinja::Error> {
        let toml = format!("{defaults}\n[[steps]]\nname = \"greeting\"\nprompt = \"Hi\"\n");
        let workflow = Workflow::from_toml_str(&toml).unwrap();
        let task = Task {
            id: 42,
            project_id: 7,
            name: None,
            status: TaskStatus::Active,
            target_step: Some("greeting".to_owned()),
            passed_steps: Vec::new(),
            properties,
            created_at: DateTime::default(),
            updated_at: DateTime::default(),
            next_process_at: DateTime::default(),
        };
        let properties = TaskProperties::parse(task.properties.as_ref(), &workflow).unwrap();
        Templates::new().render(template, &task, &properties.variables)
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    }

    fn result(status: TaskStatus, passed_steps: &[&str]) -> StepResultUpdate {
        StepResultUpdate {
            status,
            passed_steps: names(passed_steps),
        }
    }

    fn success() -> Outcome {
        Outcome::Exited(ExitStatus::Code(0))
    }

    fn failures() -> [Outcome; 4] {
        [
            Outcome::Exited(ExitStatus::Code(3)),
            Outcome::Exited(ExitStatus::Code(-1)),
            Outcome::Exited(ExitStatus::Signal(libc::SIGINT)),
            Outcome::Failed(anyhow::anyhow!("prompt must not be empty")),
        ]
    }

    #[test]
    fn renders_properties_keys_as_variables() {
        let rendered = render(
            "My name is {{ user_name }}. What is yours?",
            Some(json!({"user_name": "Alex"})),
        );

        assert_eq!(rendered.unwrap(), "My name is Alex. What is yours?");
    }

    #[test]
    fn renders_nested_properties_with_attribute_syntax() {
        let rendered = render(
            "Review {{ git.branch }}",
            Some(json!({"git": {"branch": "feat-x"}})),
        );

        assert_eq!(rendered.unwrap(), "Review feat-x");
    }

    #[test]
    fn renders_json_values_of_every_type() {
        let rendered = render(
            "{{ count }} {{ ratio }} {{ done }} {{ tags[1] }} {{ items | length }}",
            Some(
                json!({"count": 3, "ratio": 1.5, "done": true, "tags": ["a", "b"], "items": [1, 2]}),
            ),
        );

        assert_eq!(rendered.unwrap(), "3 1.5 True b 2");
    }

    #[test]
    fn keeps_rendered_values_unescaped() {
        let code = "<a href=\"x\">'&'</a>";

        let rendered = render("{{ code }}", Some(json!({ "code": code })));

        assert_eq!(rendered.unwrap(), code);
    }

    #[test]
    fn missing_variables_and_attributes_fail() {
        let cases = [
            ("{{ user_name }}", json!({"name": "Alex"})),
            ("{{ git.branch }}", json!({"git": {}})),
            ("{{ git.branch }}", json!({"git": "main"})),
            ("{% if user_name %}hi{% endif %}", json!({})),
        ];

        for (template, properties) in cases {
            let err = render(template, Some(properties)).unwrap_err();

            assert_eq!(
                err.kind(),
                minijinja::ErrorKind::UndefinedError,
                "{template}"
            );
        }
    }

    #[test]
    fn properties_other_than_an_object_give_no_variables() {
        for properties in [
            None,
            Some(Value::Null),
            Some(json!([1, 2])),
            Some(json!("user_name")),
            Some(json!({})),
        ] {
            assert!(
                render("{{ user_name }}", properties.clone()).is_err(),
                "{properties:?}"
            );
            assert_eq!(render("OK, bye!", properties).unwrap(), "OK, bye!");
        }
    }

    #[test]
    fn override_keys_are_not_template_variables() {
        let properties = json!({
            "model": "claude-fable-5-1",
            "effort": "low",
            "name": "Alice",
            "greeting": {"model": "claude-haiku-5-5", "effort": "max", "tone": "warm"},
        });

        assert_eq!(
            render("Hello {{ name }}", Some(properties.clone())).unwrap(),
            "Hello Alice"
        );
        assert_eq!(
            render("{{ greeting.tone }}", Some(properties.clone())).unwrap(),
            "warm"
        );
        for template in [
            "{{ model }}",
            "{{ effort }}",
            "{{ greeting.model }}",
            "{{ greeting.effort }}",
        ] {
            let err = render(template, Some(properties.clone())).unwrap_err();

            assert_eq!(
                err.kind(),
                minijinja::ErrorKind::UndefinedError,
                "{template}"
            );
        }
    }

    #[test]
    fn git_worktree_is_a_template_variable() {
        let rendered = render(
            "{{ git_worktree }} {{ branch }}",
            Some(json!({"git_worktree": "feat-x", "branch": "main"})),
        );

        assert_eq!(rendered.unwrap(), "feat-x main");
    }

    #[test]
    fn renders_task_and_project_ids_from_the_garage_object() {
        for properties in [
            None,
            Some(Value::Null),
            Some(json!([1, 2])),
            Some(json!({})),
        ] {
            let rendered = render(
                "{{ garage.task_id }}/{{ garage.project_id }}",
                properties.clone(),
            );

            assert_eq!(rendered.unwrap(), "42/7", "{properties:?}");
        }
    }

    #[test]
    fn stored_garage_key_is_ignored_for_templates() {
        let properties = Some(json!({"garage": {"task_id": 99, "extra": "x"}}));

        assert_eq!(
            render("{{ garage.task_id }}", properties.clone()).unwrap(),
            "42"
        );
        let err = render("{{ garage.extra }}", properties).unwrap_err();
        assert_eq!(err.kind(), minijinja::ErrorKind::UndefinedError);
    }

    const DEFAULTS: &str = "[properties]\nmodel = \"claude-opus-4-6\"\neffort = \"low\"\ngit_base_branch = \"origin/main\"\n\n[properties.git]\nremote = \"origin\"\nbase_branch = \"origin/main\"\n";

    #[test]
    fn renders_default_properties_missing_from_the_task() {
        for properties in [None, Some(json!({})), Some(json!({"user_name": "Alex"}))] {
            assert_eq!(
                render_with_defaults("{{ git_base_branch }}", properties.clone(), DEFAULTS)
                    .unwrap(),
                "origin/main",
                "{properties:?}"
            );
        }
        assert_eq!(
            render_with_defaults(
                "{{ git_base_branch }}",
                Some(json!({"git_base_branch": "origin/dev"})),
                DEFAULTS
            )
            .unwrap(),
            "origin/dev"
        );
    }

    #[test]
    fn renders_nested_defaults_merged_with_the_task_object() {
        let rendered = render_with_defaults(
            "{{ git.base_branch }} {{ git.remote }} {{ git.branch }}",
            Some(json!({"git": {"base_branch": "origin/dev", "branch": "feature"}})),
            DEFAULTS,
        );

        assert_eq!(rendered.unwrap(), "origin/dev origin feature");
    }

    #[test]
    fn task_value_that_is_not_an_object_hides_nested_defaults() {
        let err = render_with_defaults("{{ git.remote }}", Some(json!({"git": "none"})), DEFAULTS)
            .unwrap_err();

        assert_eq!(err.kind(), minijinja::ErrorKind::UndefinedError);
    }

    #[test]
    fn default_model_and_effort_are_not_template_variables() {
        for template in ["{{ model }}", "{{ effort }}"] {
            let err = render_with_defaults(template, Some(json!({})), DEFAULTS).unwrap_err();

            assert_eq!(
                err.kind(),
                minijinja::ErrorKind::UndefinedError,
                "{template}"
            );
        }
    }

    #[test]
    fn garage_object_is_not_affected_by_defaults() {
        let rendered = render_with_defaults(
            "{{ garage.task_id }}/{{ garage.project_id }} {{ git_base_branch }}",
            Some(json!({"garage": {"task_id": 99}})),
            DEFAULTS,
        );

        assert_eq!(rendered.unwrap(), "42/7 origin/main");
    }

    #[test]
    fn garage_object_coexists_with_properties_variables() {
        let rendered = render(
            "{{ branch }} {{ garage.task_id }}",
            Some(json!({"branch": "feat-x"})),
        );

        assert_eq!(rendered.unwrap(), "feat-x 42");
    }

    #[test]
    fn old_garage_variables_are_not_predefined() {
        for template in ["{{ garage_task_id }}", "{{ garage_project_id }}"] {
            let err = render(template, Some(json!({}))).unwrap_err();

            assert_eq!(
                err.kind(),
                minijinja::ErrorKind::UndefinedError,
                "{template}"
            );
        }
    }

    fn render_queues(
        queues: &str,
        properties: Option<Value>,
        defaults: &str,
    ) -> anyhow::Result<Vec<String>> {
        let toml = format!(
            "{defaults}\n[[steps]]\nname = \"run_tests\"\nprompt = \"Run\"\nqueues = {queues}\n"
        );
        let workflow = Workflow::from_toml_str(&toml).unwrap();
        let task = Task {
            id: 42,
            project_id: 7,
            name: None,
            status: TaskStatus::Active,
            target_step: Some("run_tests".to_owned()),
            passed_steps: Vec::new(),
            properties,
            created_at: DateTime::default(),
            updated_at: DateTime::default(),
            next_process_at: DateTime::default(),
        };
        let step = workflow.step("run_tests").unwrap();
        let rendered =
            Templates::new().render_step(&task, step, PathBuf::from("/work"), &workflow)?;
        Ok(rendered.queues.into_iter().collect())
    }

    #[test]
    fn step_without_queues_renders_none() {
        assert_eq!(render_queues("[]", None, "").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn renders_queues_with_task_properties_and_the_garage_object() {
        let rendered = render_queues(
            r#"["tests", "{{ git.worktree }}-code", "task-{{ garage.task_id }}"]"#,
            Some(json!({"git": {"worktree": "w1"}})),
            "",
        );

        assert_eq!(rendered.unwrap(), ["task-42", "tests", "w1-code"]);
    }

    #[test]
    fn renders_queues_with_default_properties() {
        let rendered = render_queues(r#"["{{ git_base_branch }}-x"]"#, Some(json!({})), DEFAULTS);

        assert_eq!(rendered.unwrap(), ["origin/main-x"]);
    }

    #[test]
    fn rendered_queues_are_sorted_and_duplicates_count_once() {
        let rendered = render_queues(
            r#"["b", "{{ name }}", "a", "b"]"#,
            Some(json!({"name": "a"})),
            "",
        );

        assert_eq!(rendered.unwrap(), ["a", "b"]);
    }

    #[test]
    fn rendered_queue_names_are_kept_exactly() {
        let rendered = render_queues(
            r#"["{{ name }}", "Tests", "tests"]"#,
            Some(json!({"name": " tests "})),
            "",
        );

        assert_eq!(rendered.unwrap(), [" tests ", "Tests", "tests"]);
    }

    #[test]
    fn missing_queue_variable_fails_naming_the_step_and_entry() {
        let err = render_queues(r#"["tests", "{{ missing }}"]"#, Some(json!({})), "").unwrap_err();

        let message = garage_common::format_error(err.as_ref());
        assert!(
            message.starts_with("failed to render queue '{{ missing }}' of step 'run_tests': "),
            "{message}"
        );
    }

    #[test]
    fn queue_rendering_to_a_blank_name_fails_naming_the_step_and_entry() {
        for name in ["", "  "] {
            let err =
                render_queues(r#"["{{ name }}"]"#, Some(json!({ "name": name })), "").unwrap_err();

            assert_eq!(
                err.to_string(),
                "queue '{{ name }}' of step 'run_tests' renders to a blank name",
                "{name:?}"
            );
        }
    }

    #[test]
    fn prompt_failure_is_reported_before_queue_failure() {
        let toml =
            "[[steps]]\nname = \"run_tests\"\nprompt = \"{{ a }}\"\nqueues = [\"{{ b }}\"]\n";
        let workflow = Workflow::from_toml_str(toml).unwrap();
        let task = Task {
            id: 1,
            project_id: 1,
            name: None,
            status: TaskStatus::Active,
            target_step: Some("run_tests".to_owned()),
            passed_steps: Vec::new(),
            properties: None,
            created_at: DateTime::default(),
            updated_at: DateTime::default(),
            next_process_at: DateTime::default(),
        };
        let step = workflow.step("run_tests").unwrap();

        let Err(err) = Templates::new().render_step(&task, step, PathBuf::from("/work"), &workflow)
        else {
            panic!("expected a render failure");
        };

        assert_eq!(err.to_string(), "failed to render prompt");
    }

    #[test]
    fn dependency_success_passes_it_and_stays_active() {
        assert_eq!(
            next_state(
                &names(&["create_worktree"]),
                "checkout_branch",
                "write_code",
                &success()
            ),
            result(TaskStatus::Active, &["create_worktree", "checkout_branch"])
        );
    }

    #[test]
    fn target_success_finishes_task() {
        assert_eq!(
            next_state(&[], "greeting", "greeting", &success()),
            result(TaskStatus::Finished, &["greeting"])
        );
    }

    #[test]
    fn success_does_not_pass_a_step_twice() {
        let passed = names(&["greeting", "prepare"]);

        assert_eq!(
            next_state(&passed, "greeting", "greeting", &success()),
            result(TaskStatus::Finished, &["greeting", "prepare"])
        );
    }

    #[test]
    fn failure_drafts_task_keeping_passed_steps() {
        let passed = names(&["create_worktree"]);
        for running in ["prepare", "greeting"] {
            for outcome in failures() {
                assert_eq!(
                    next_state(&passed, running, "greeting", &outcome),
                    result(TaskStatus::Draft, &["create_worktree"]),
                    "{running} {outcome}"
                );
            }
        }
    }

    #[test]
    fn outcome_names_the_result() {
        let render_error = anyhow::anyhow!("undefined value").context("failed to render prompt");
        let cases = [
            (Outcome::Exited(ExitStatus::Code(0)), "success"),
            (Outcome::Exited(ExitStatus::Code(3)), "exit code 3"),
            (Outcome::Exited(ExitStatus::Signal(2)), "signal 2"),
            (Outcome::Interrupted, "interrupted"),
            (
                Outcome::Failed(render_error),
                "failed to render prompt: undefined value",
            ),
        ];

        for (outcome, expected) in cases {
            assert_eq!(outcome.to_string(), expected);
        }
    }
}
