use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::pin::pin;
use std::sync;
use std::time::Duration;

use anyhow::Context;
use autopilot_common::{ProjectFilter, Task, TaskFilter, TaskStatus, TaskUpdate, format_error};
use autopilot_executor::{Executor, ExitStatus, Output, Request};
use autopilot_storage::{Storage, StorageError};
use autopilot_workflow::Workflow;
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior};
use serde_json::{Map, Value};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::metadata::TaskMetadata;
use crate::pool::{Shutdown, Worker};

const TASK_ID: &str = "autopilot_task_id";
const PROJECT_ID: &str = "autopilot_project_id";
const MAX_RETRIES: u32 = 5;

fn task_label(id: i64, name: Option<&str>) -> String {
    match name {
        Some(name) => format!("task {id} '{name}'"),
        None => format!("task {id}"),
    }
}

pub struct Server {
    workflow: sync::Mutex<Workflow>,
    workflow_path: PathBuf,
    storage: Storage,
    templates: Templates,
    output: Mutex<()>,
    open_runs: sync::Mutex<HashSet<i64>>,
    running_steps: sync::Mutex<HashMap<i64, String>>,
}

pub struct Job {
    task: Task,
    step: StepSpec,
    target: StepSpec,
    dir: Option<PathBuf>,
    workflow: Workflow,
}

struct StepSpec {
    name: String,
    prompt: String,
    model: autopilot_common::Model,
    effort: autopilot_common::Effort,
}

impl StepSpec {
    fn from_step(step: &autopilot_workflow::Step) -> Self {
        StepSpec {
            name: step.name().to_owned(),
            prompt: step.prompt().to_owned(),
            model: step.model(),
            effort: step.effort(),
        }
    }
}

impl Server {
    pub fn new(workflow: Workflow, workflow_path: PathBuf, storage: Storage) -> Self {
        Server {
            workflow: sync::Mutex::new(workflow),
            workflow_path,
            storage,
            templates: Templates::new(),
            output: Mutex::new(()),
            open_runs: sync::Mutex::new(HashSet::new()),
            running_steps: sync::Mutex::new(HashMap::new()),
        }
    }

    pub async fn close(&self) {
        self.storage.close().await;
    }

    async fn find_jobs(&self, running: &HashSet<i64>, limit: usize) -> anyhow::Result<Vec<Job>> {
        let workflow = self.workflow.lock().unwrap().clone();
        let active = TaskFilter {
            status: Some(TaskStatus::Active),
            ..TaskFilter::default()
        };
        let tasks = self.storage.get_tasks(active).await?;
        let candidates: Vec<_> = tasks
            .into_iter()
            .filter(|task| !running.contains(&task.id))
            .filter_map(|task| {
                let target = workflow.step(task.target_step.as_deref()?)?;
                Some((task, target))
            })
            .take(limit)
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let directories: HashMap<i64, Option<String>> = self
            .storage
            .get_projects(ProjectFilter::default())
            .await?
            .into_iter()
            .map(|project| (project.id, project.directory))
            .collect();
        candidates
            .into_iter()
            .map(|(task, target)| {
                let dir = directories
                    .get(&task.project_id)
                    .ok_or(StorageError::ProjectNotFound(task.project_id))?
                    .as_deref()
                    .map(PathBuf::from);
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
                Ok(Job {
                    task,
                    step: StepSpec::from_step(step),
                    target: StepSpec::from_step(target),
                    dir,
                    workflow: workflow.clone(),
                })
            })
            .collect()
    }

    fn request(
        &self,
        task: &Task,
        step: &StepSpec,
        dir: Option<PathBuf>,
        workflow: &Workflow,
    ) -> anyhow::Result<Request> {
        let metadata = TaskMetadata::parse(task.metadata.as_ref(), workflow)?;
        let prompt = self
            .templates
            .render(&step.prompt, task, &metadata.variables)
            .context("failed to render prompt")?;
        Ok(Request {
            prompt,
            model: metadata.model_for(&step.name, step.model),
            effort: metadata.effort_for(&step.name, step.effort),
            dir,
            worktree: metadata.worktree,
        })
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
        step: &StepSpec,
        target: &StepSpec,
        outcome: &Outcome,
    ) -> bool {
        let label = task_label(task.id, task.name.as_deref());
        let step_finished = format!("{label}: step '{}' finished: {outcome}", step.name);
        let mut delay = Duration::from_millis(100);
        for attempt in 0..=MAX_RETRIES {
            let current = match self.storage.get_task(task.id).await {
                Ok(current) => current,
                Err(err) => {
                    if attempt < MAX_RETRIES {
                        warn!(
                            "{step_finished}, failed to save (attempt {}/{}): {}",
                            attempt + 1,
                            MAX_RETRIES,
                            format_error(&err)
                        );
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(5));
                        continue;
                    }
                    error!(
                        "{step_finished}, failed to save the result after {} attempts: {}",
                        MAX_RETRIES + 1,
                        format_error(&err)
                    );
                    return false;
                }
            };
            if current.status != TaskStatus::Active {
                info!("{step_finished}");
                info!(
                    "{label}: finished, now {}: status changed during step '{}'",
                    current.status, step.name
                );
                return true;
            }
            let next = next_state(&current.passed_steps, &step.name, target, outcome);
            let update = TaskUpdate {
                id: task.id,
                status: Some(next.status),
                target_step: Some(next.target_step.clone()),
                passed_steps: Some(next.passed_steps.clone()),
                ..TaskUpdate::default()
            };
            match self.storage.transition_task(&current, update).await {
                Ok(Some(saved)) => {
                    info!("{step_finished}");
                    match saved.status {
                        TaskStatus::Finished => {
                            info!(
                                "{label}: finished, now FINISHED: target step '{}' passed",
                                target.name
                            );
                        }
                        TaskStatus::Draft => {
                            info!("{label}: finished, now DRAFT: step '{}' failed", step.name);
                        }
                        TaskStatus::Active if matches!(outcome, Outcome::Interrupted) => {
                            info!(
                                "{label}: stopped, still ACTIVE: step '{}' interrupted",
                                step.name
                            );
                        }
                        _ => return false,
                    }
                    return true;
                }
                Ok(None) => {
                    warn!("{step_finished}, task changed during the run, result discarded");
                    return false;
                }
                Err(err) => {
                    if attempt < MAX_RETRIES {
                        warn!(
                            "{step_finished}, failed to save (attempt {}/{}): {}",
                            attempt + 1,
                            MAX_RETRIES,
                            format_error(&err)
                        );
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(5));
                    } else {
                        error!(
                            "{step_finished}, failed to save the result after {} attempts: {}",
                            MAX_RETRIES + 1,
                            format_error(&err)
                        );
                    }
                }
            }
        }
        false
    }

    async fn draft_crashed(&self, id: i64) {
        let step_name = self.running_steps.lock().unwrap().remove(&id);
        self.open_runs.lock().unwrap().remove(&id);
        let task = match self.storage.get_task(id).await {
            Ok(task) => task,
            Err(err) => {
                error!(
                    "task {id}: crashed, failed to read the task: {}",
                    format_error(&err)
                );
                return;
            }
        };
        let label = task_label(id, task.name.as_deref());
        if let Some(step) = &step_name {
            info!("{label}: step '{step}' crashed");
        }
        if task.status != TaskStatus::Active {
            if let Some(step) = &step_name {
                info!(
                    "{label}: finished, now {}: status changed during step '{step}'",
                    task.status
                );
            } else {
                warn!("{label}: crashed, task changed during the run, leaving it as is");
            }
            return;
        }
        let update = TaskUpdate {
            id,
            status: Some(TaskStatus::Draft),
            ..TaskUpdate::default()
        };
        match self.storage.transition_task(&task, update).await {
            Ok(Some(_)) => {
                if let Some(step) = &step_name {
                    info!("{label}: finished, now DRAFT: step '{step}' crashed");
                } else {
                    info!("{label}: crashed, now DRAFT");
                }
            }
            Ok(None) => {
                warn!("{label}: crashed, task changed during the run, leaving it as is");
            }
            Err(err) => error!(
                "{label}: crashed, failed to update the task: {}",
                format_error(&err)
            ),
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
            error!("failed to read tasks: {}", format_error(err.as_ref()));
            Vec::new()
        })
    }

    async fn run_job(&self, job: Job, shutdown: Shutdown) {
        let Job {
            task,
            step,
            target,
            dir,
            workflow,
        } = job;
        let label = task_label(task.id, task.name.as_deref());
        self.running_steps
            .lock()
            .unwrap()
            .insert(task.id, step.name.clone());
        let first_step = self.open_runs.lock().unwrap().insert(task.id);
        if first_step {
            info!("{label}: started, target step '{}'", target.name);
        }
        info!("{label}: step '{}' started", step.name);
        let outcome = match self.request(&task, &step, dir, &workflow) {
            Ok(request) => self.execute(&label, &step.name, request, shutdown).await,
            Err(err) => Outcome::Failed(err),
        };
        let run_ended = self.save_with_retry(&task, &step, &target, &outcome).await;
        if run_ended {
            self.open_runs.lock().unwrap().remove(&task.id);
        }
        self.running_steps.lock().unwrap().remove(&task.id);
    }

    async fn job_crashed(&self, id: i64) {
        self.draft_crashed(id).await;
    }

    fn reload(&self) -> bool {
        match Workflow::load(&self.workflow_path) {
            Ok(new) => {
                *self.workflow.lock().unwrap() = new;
                info!("workflow '{}' loaded", self.workflow_path.display());
                true
            }
            Err(err) => {
                error!("{}", format_error(&err));
                false
            }
        }
    }
}

struct Templates(Environment<'static>);

impl Templates {
    fn new() -> Self {
        let mut environment = Environment::new();
        environment.set_undefined_behavior(UndefinedBehavior::Strict);
        Templates(environment)
    }

    fn render(
        &self,
        template: &str,
        task: &Task,
        metadata: &Map<String, Value>,
    ) -> Result<String, minijinja::Error> {
        let mut variables = metadata.clone();
        variables.insert(TASK_ID.to_owned(), Value::from(task.id));
        variables.insert(PROJECT_ID.to_owned(), Value::from(task.project_id));
        self.0.render_str(template, Serde(variables))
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
        matches!(self, Outcome::Exited(ExitStatus::Code(0)))
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Exited(ExitStatus::Code(0)) => f.write_str("success"),
            Outcome::Exited(ExitStatus::Code(code)) => write!(f, "exit code {code}"),
            Outcome::Exited(ExitStatus::Signal(signal)) => write!(f, "signal {signal}"),
            Outcome::Exited(ExitStatus::Unknown) => f.write_str("unknown exit status"),
            Outcome::Interrupted => f.write_str("interrupted"),
            Outcome::Failed(err) => f.write_str(&format_error(err.as_ref())),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct NextState {
    status: TaskStatus,
    target_step: String,
    passed_steps: Vec<String>,
}

fn next_state(
    passed_steps: &[String],
    step_name: &str,
    target: &StepSpec,
    outcome: &Outcome,
) -> NextState {
    let mut passed_steps = passed_steps.to_vec();
    if matches!(outcome, Outcome::Interrupted) {
        return NextState {
            status: TaskStatus::Active,
            target_step: target.name.clone(),
            passed_steps,
        };
    }
    if !outcome.succeeded() {
        return NextState {
            status: TaskStatus::Draft,
            target_step: target.name.clone(),
            passed_steps,
        };
    }
    if !passed_steps.iter().any(|s| s == step_name) {
        passed_steps.push(step_name.to_owned());
    }
    let status = if step_name == target.name {
        TaskStatus::Finished
    } else {
        TaskStatus::Active
    };
    NextState {
        status,
        target_step: target.name.clone(),
        passed_steps,
    }
}

#[cfg(test)]
mod tests {
    use autopilot_common::{Effort, Model};
    use chrono::DateTime;
    use serde_json::json;

    use super::*;

    fn render(template: &str, metadata: Option<Value>) -> Result<String, minijinja::Error> {
        let toml = "[[steps]]\nname = \"greeting\"\nprompt = \"Hi\"\n";
        let workflow = Workflow::from_toml_str(toml).unwrap();
        let task = Task {
            id: 42,
            project_id: 7,
            name: None,
            status: TaskStatus::Active,
            target_step: Some("greeting".to_owned()),
            passed_steps: Vec::new(),
            metadata,
            created_at: DateTime::default(),
            updated_at: DateTime::default(),
        };
        let metadata = TaskMetadata::parse(task.metadata.as_ref(), &workflow).unwrap();
        Templates::new().render(template, &task, &metadata.variables)
    }

    fn step_ref(name: &str) -> StepSpec {
        StepSpec {
            name: name.to_owned(),
            prompt: "Hi".to_owned(),
            model: Model::default(),
            effort: Effort::default(),
        }
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    }

    fn state(status: TaskStatus, target_step: &str, passed_steps: &[&str]) -> NextState {
        NextState {
            status,
            target_step: target_step.to_owned(),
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
    fn renders_metadata_keys_as_variables() {
        let rendered = render(
            "My name is {{ user_name }}. What is yours?",
            Some(json!({"user_name": "Alex"})),
        );

        assert_eq!(rendered.unwrap(), "My name is Alex. What is yours?");
    }

    #[test]
    fn renders_nested_metadata_with_attribute_syntax() {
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

        for (template, metadata) in cases {
            let err = render(template, Some(metadata)).unwrap_err();

            assert_eq!(
                err.kind(),
                minijinja::ErrorKind::UndefinedError,
                "{template}"
            );
        }
    }

    #[test]
    fn metadata_other_than_an_object_gives_no_variables() {
        for metadata in [
            None,
            Some(Value::Null),
            Some(json!([1, 2])),
            Some(json!("user_name")),
            Some(json!({})),
        ] {
            assert!(
                render("{{ user_name }}", metadata.clone()).is_err(),
                "{metadata:?}"
            );
            assert_eq!(render("OK, bye!", metadata).unwrap(), "OK, bye!");
        }
    }

    #[test]
    fn override_keys_are_not_template_variables() {
        let metadata = json!({
            "model": "claude-fable-5-1",
            "effort": "low",
            "name": "Alice",
            "greeting": {"model": "claude-haiku-5-5", "effort": "max", "tone": "warm"},
        });

        assert_eq!(
            render("Hello {{ name }}", Some(metadata.clone())).unwrap(),
            "Hello Alice"
        );
        assert_eq!(
            render("{{ greeting.tone }}", Some(metadata.clone())).unwrap(),
            "warm"
        );
        for template in [
            "{{ model }}",
            "{{ effort }}",
            "{{ greeting.model }}",
            "{{ greeting.effort }}",
        ] {
            let err = render(template, Some(metadata.clone())).unwrap_err();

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
    fn renders_task_and_project_ids() {
        for metadata in [
            None,
            Some(Value::Null),
            Some(json!([1, 2])),
            Some(json!({})),
        ] {
            let rendered = render(
                "{{ autopilot_task_id }} {{ autopilot_project_id }}",
                metadata.clone(),
            );

            assert_eq!(rendered.unwrap(), "42 7", "{metadata:?}");
        }
    }

    #[test]
    fn task_and_project_ids_override_metadata() {
        let rendered = render(
            "{{ autopilot_task_id }} {{ autopilot_project_id }}",
            Some(json!({"autopilot_task_id": "fake", "autopilot_project_id": 1})),
        );

        assert_eq!(rendered.unwrap(), "42 7");
    }

    #[test]
    fn task_and_project_ids_coexist_with_metadata_variables() {
        let rendered = render(
            "{{ branch }} {{ autopilot_task_id }}",
            Some(json!({"branch": "feat-x"})),
        );

        assert_eq!(rendered.unwrap(), "feat-x 42");
    }

    #[test]
    fn dependency_success_passes_it_and_keeps_target_step() {
        let target = step_ref("write_code");

        assert_eq!(
            next_state(
                &names(&["create_worktree"]),
                "checkout_branch",
                &target,
                &success()
            ),
            state(
                TaskStatus::Active,
                "write_code",
                &["create_worktree", "checkout_branch"]
            )
        );
    }

    #[test]
    fn target_success_finishes_task() {
        let target = step_ref("greeting");

        assert_eq!(
            next_state(&[], &target.name, &target, &success()),
            state(TaskStatus::Finished, "greeting", &["greeting"])
        );
    }

    #[test]
    fn success_does_not_pass_a_step_twice() {
        let target = step_ref("greeting");
        let passed = names(&["greeting", "prepare"]);

        assert_eq!(
            next_state(&passed, &target.name, &target, &success()),
            state(TaskStatus::Finished, "greeting", &["greeting", "prepare"])
        );
    }

    #[test]
    fn failure_drafts_task_keeping_target_and_passed_steps() {
        let passed = names(&["create_worktree"]);
        let target = step_ref("greeting");
        for running in ["prepare", &target.name] {
            for outcome in failures() {
                assert_eq!(
                    next_state(&passed, running, &target, &outcome),
                    state(TaskStatus::Draft, "greeting", &["create_worktree"]),
                    "{running} {outcome}"
                );
            }
        }
    }

    #[test]
    fn interrupted_keeps_task_active_without_touching_passed_steps() {
        let passed = names(&["create_worktree"]);
        let target = step_ref("greeting");

        for running in ["prepare", &target.name] {
            assert_eq!(
                next_state(&passed, running, &target, &Outcome::Interrupted),
                state(TaskStatus::Active, "greeting", &["create_worktree"]),
                "{running}"
            );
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
