use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{self, Arc};
use std::time::Duration;

use anyhow::Context;
use garage_common::{ProjectFilter, RESERVED_PROPERTY, Task, TaskFilter, TaskStatus};
use garage_executor::{Executor, ExitStatus, Output, Request};
use garage_storage::{SaveStepResult, StepResultUpdate, Storage, StorageError};
use garage_workflow::Workflow;
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior};
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::pool::{ReloadResult, Shutdown, StopRequester, Worker};
use crate::properties::TaskProperties;

const MAX_ATTEMPTS: u32 = 5;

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
    output: Mutex<()>,
    open_runs: sync::Mutex<HashSet<i64>>,
    running_steps: sync::Mutex<HashMap<i64, String>>,
}

pub struct Job {
    task: Task,
    step: StepSpec,
    target: StepSpec,
    dir: PathBuf,
    workflow: Arc<Workflow>,
}

struct StepSpec {
    name: String,
    prompt: String,
    model: garage_common::Model,
    effort: garage_common::Effort,
}

impl StepSpec {
    fn from_step(step: &garage_workflow::Step) -> Self {
        Self {
            name: step.name().to_owned(),
            prompt: step.prompt().to_owned(),
            model: step.model().clone(),
            effort: step.effort(),
        }
    }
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
        let active = TaskFilter {
            status: Some(TaskStatus::Active),
            ..TaskFilter::default()
        };
        let tasks = self.storage.get_tasks(active).await?;
        let mut candidates = Vec::new();
        for task in tasks {
            if running.contains(&task.id) {
                continue;
            }
            let Some(target) = task
                .target_step
                .as_deref()
                .and_then(|name| workflow.step(name))
            else {
                continue;
            };
            candidates.push((task, target));
            if candidates.len() >= limit {
                break;
            }
        }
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
        candidates
            .into_iter()
            .map(|(task, target)| {
                let dir = directories
                    .get(&task.project_id)
                    .ok_or(StorageError::ProjectNotFound(task.project_id))
                    .map(PathBuf::from)?;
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
                    workflow: Arc::clone(&workflow),
                })
            })
            .collect()
    }

    fn request(
        &self,
        task: &Task,
        step: &StepSpec,
        dir: PathBuf,
        workflow: &Workflow,
    ) -> anyhow::Result<Request> {
        let properties = TaskProperties::parse(task.properties.as_ref(), workflow)?;
        let prompt = self
            .templates
            .render(&step.prompt, task, &properties.variables)
            .context("failed to render prompt")?;
        Ok(Request {
            prompt,
            model: properties.model_for(&step.name, &step.model).clone(),
            effort: properties.effort_for(&step.name, step.effort),
            dir,
            worktree: properties.worktree,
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
        outcome: &Outcome,
        stopper: &StopRequester,
    ) -> SaveOutcome {
        let fallback_label = task_label(task.id, task.name.as_deref());
        let mut delay = Duration::from_millis(100);
        for attempt in 1..=MAX_ATTEMPTS {
            let step_name = step.name.clone();
            let result = self
                .storage
                .save_step_result(task.id, |fresh| {
                    if matches!(outcome, Outcome::Interrupted) {
                        return None;
                    }
                    let target = fresh.target_step.as_deref().unwrap_or("");
                    Some(next_state(&fresh.passed_steps, &step_name, target, outcome))
                })
                .await;
            match result {
                Ok(SaveStepResult::Saved(saved)) => {
                    let label = task_label(task.id, saved.name.as_deref());
                    info!("{label}: step '{}' finished: {outcome}", step.name);
                    match saved.status {
                        TaskStatus::Finished => {
                            let target = saved.target_step.as_deref().unwrap_or("");
                            info!("{label}: finished, now FINISHED: target step '{target}' passed");
                        }
                        TaskStatus::Draft => {
                            info!("{label}: finished, now DRAFT: step '{}' failed", step.name);
                        }
                        _ => return SaveOutcome::RunContinues,
                    }
                    return SaveOutcome::RunEnded;
                }
                Ok(SaveStepResult::Unchanged(fresh)) => {
                    let label = task_label(task.id, fresh.name.as_deref());
                    info!("{label}: step '{}' finished: {outcome}", step.name);
                    if fresh.status == TaskStatus::Active {
                        info!(
                            "{label}: stopped, still ACTIVE: step '{}' interrupted",
                            step.name
                        );
                    } else {
                        info!(
                            "{label}: finished, now {}: status changed during step '{}'",
                            fresh.status, step.name
                        );
                    }
                    return SaveOutcome::RunEnded;
                }
                Err(err) => {
                    let step_finished =
                        format!("{fallback_label}: step '{}' finished: {outcome}", step.name);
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
        let step_name = self
            .running_steps
            .lock()
            .expect("running_steps lock")
            .remove(&id);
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
                if let Some(step) = &step_name {
                    info!("{label}: step '{step}' crashed");
                    info!("{label}: finished, now DRAFT: step '{step}' crashed");
                } else {
                    info!("{label}: crashed, now DRAFT");
                }
            }
            Ok(SaveStepResult::Unchanged(task)) => {
                let label = task_label(id, task.name.as_deref());
                if let Some(step) = &step_name {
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
            dir,
            workflow,
        } = job;
        let label = task_label(task.id, task.name.as_deref());
        self.running_steps
            .lock()
            .expect("running_steps lock")
            .insert(task.id, step.name.clone());
        let first_step = self
            .open_runs
            .lock()
            .expect("open_runs lock")
            .insert(task.id);
        if first_step {
            info!("{label}: started, target step '{}'", target.name);
        }
        info!("{label}: step '{}' started", step.name);
        let stop = shutdown.stop_requester();
        let outcome = match self.request(&task, &step, dir, &workflow) {
            Ok(request) => self.execute(&label, &step.name, request, shutdown).await,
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
