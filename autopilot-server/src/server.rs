use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::pin::pin;
use std::time::Duration;

use anyhow::Context;
use autopilot_common::{ProjectFilter, Task, TaskFilter, TaskStatus, TaskUpdate, format_error};
use autopilot_executor::{CancelSignal, Executor, ExitStatus, Output, Request};
use autopilot_storage::{Storage, StorageError};
use autopilot_workflow::Workflow;
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior};
use serde_json::{Map, Value};
use tokio::signal::unix::{self, Signal, SignalKind};
use tracing::{error, info, warn};

use crate::keyboard::Keyboard;
use crate::metadata::TaskMetadata;

const TASK_ID: &str = "autopilot_task_id";
const PROJECT_ID: &str = "autopilot_project_id";
const MAX_RETRIES: u32 = 5;

pub struct Server {
    workflow: Workflow,
    storage: Storage,
    interval: Duration,
    templates: Templates,
}

struct Job<'a> {
    task: Task,
    step: StepRef<'a>,
    target: StepRef<'a>,
    dir: Option<PathBuf>,
}

struct StepRef<'a> {
    name: &'a str,
    prompt: &'a str,
    model: autopilot_common::Model,
    effort: autopilot_common::Effort,
    on_complete: Option<&'a str>,
}

impl<'a> StepRef<'a> {
    fn from_step(step: &'a autopilot_workflow::Step) -> Self {
        StepRef {
            name: step.name(),
            prompt: step.prompt(),
            model: step.model(),
            effort: step.effort(),
            on_complete: step.on_complete(),
        }
    }
}

enum AfterJob {
    Continue,
    Stop,
}

impl Server {
    pub fn new(workflow: Workflow, storage: Storage, interval: Duration) -> Self {
        Server {
            workflow,
            storage,
            interval,
            templates: Templates::new(),
        }
    }

    pub async fn run(self) -> anyhow::Result<()> {
        let mut signals = Signals::new().context("failed to listen for signals")?;
        let mut keyboard = Keyboard::listen().context("failed to listen for keys")?;
        loop {
            let next = tokio::select! {
                biased;
                _ = signals.recv() => break,
                () = keyboard.exit_request() => break,
                next = self.next_job() => next,
            };
            match next {
                Ok(Some(job)) => {
                    if let AfterJob::Stop = self.run_job(job, &mut signals, &mut keyboard).await {
                        break;
                    }
                    continue;
                }
                Ok(None) => {}
                Err(err) => error!("failed to read tasks: {}", format_error(err.as_ref())),
            }
            tokio::select! {
                _ = signals.recv() => break,
                () = keyboard.exit_request() => break,
                () = tokio::time::sleep(self.interval) => {}
            }
        }
        self.storage.close().await;
        Ok(())
    }

    async fn next_job(&self) -> anyhow::Result<Option<Job<'_>>> {
        let active = TaskFilter {
            status: Some(TaskStatus::Active),
            ..TaskFilter::default()
        };
        let tasks = self.storage.get_tasks(active).await?;
        let Some((task, target)) = tasks.into_iter().find_map(|task| {
            let target = self.workflow.step(task.target_step.as_deref()?)?;
            Some((task, target))
        }) else {
            return Ok(None);
        };
        let project = self
            .storage
            .get_projects(ProjectFilter {
                id: Some(task.project_id),
            })
            .await?
            .pop()
            .ok_or(StorageError::ProjectNotFound(task.project_id))?;
        let step = self
            .workflow
            .dependencies(target)
            .into_iter()
            .find(|dependency| !task.passed_steps.contains(&dependency.name().to_owned()))
            .unwrap_or(target);
        Ok(Some(Job {
            task,
            step: StepRef::from_step(step),
            target: StepRef::from_step(target),
            dir: project.directory.map(PathBuf::from),
        }))
    }

    async fn run_job(
        &self,
        job: Job<'_>,
        signals: &mut Signals,
        keyboard: &mut Keyboard,
    ) -> AfterJob {
        let Job {
            task,
            step,
            target,
            dir,
        } = job;
        info!("task {}: running step '{}'", task.id, step.name);
        let (outcome, stopping) = match self.request(&task, &step, dir) {
            Ok(request) => execute(request, signals, keyboard).await,
            Err(err) => (Outcome::Failed(err), false),
        };
        self.save_with_retry(&task, &step, &target, &outcome).await;
        if stopping {
            AfterJob::Stop
        } else {
            AfterJob::Continue
        }
    }

    fn request(
        &self,
        task: &Task,
        step: &StepRef<'_>,
        dir: Option<PathBuf>,
    ) -> anyhow::Result<Request> {
        let metadata = TaskMetadata::parse(task.metadata.as_ref(), &self.workflow)?;
        let prompt = self
            .templates
            .render(step.prompt, task, &metadata.variables)
            .context("failed to render prompt")?;
        Ok(Request {
            prompt,
            model: metadata.model_for(step.name, step.model),
            effort: metadata.effort_for(step.name, step.effort),
            dir,
            worktree: metadata.worktree,
        })
    }

    async fn save_with_retry(
        &self,
        task: &Task,
        step: &StepRef<'_>,
        target: &StepRef<'_>,
        outcome: &Outcome,
    ) {
        let next = next_state(&task.passed_steps, step.name, target, outcome);
        let update = TaskUpdate {
            id: task.id,
            status: Some(next.status),
            target_step: Some(next.target_step.clone()),
            passed_steps: Some(next.passed_steps.clone()),
            ..TaskUpdate::default()
        };
        let mut delay = Duration::from_millis(100);
        for attempt in 0..=MAX_RETRIES {
            match self.storage.transition_task(task, update.clone()).await {
                Ok(Some(saved)) => {
                    info!(
                        "task {}: {outcome}, now {} on target step '{}'",
                        saved.id,
                        saved.status,
                        saved.target_step.as_deref().unwrap_or_default()
                    );
                    return;
                }
                Ok(None) => {
                    warn!(
                        "task {}: {outcome}, task changed during the run, discarding result",
                        task.id
                    );
                    return;
                }
                Err(err) => {
                    if attempt < MAX_RETRIES {
                        warn!(
                            "task {}: {outcome}, failed to save (attempt {}/{}): {}",
                            task.id,
                            attempt + 1,
                            MAX_RETRIES,
                            format_error(&err)
                        );
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(5));
                    } else {
                        error!(
                            "task {}: {outcome}, failed to update the task after {} attempts: {}",
                            task.id,
                            MAX_RETRIES + 1,
                            format_error(&err)
                        );
                    }
                }
            }
        }
    }
}

async fn execute(
    request: Request,
    signals: &mut Signals,
    keyboard: &mut Keyboard,
) -> (Outcome, bool) {
    let executor = Executor::new(request);
    let cancel = executor.cancel_handle();
    let mut execution = pin!(executor.run());
    let mut stopping = false;
    let result = loop {
        tokio::select! {
            biased;
            result = &mut execution => break result,
            signal = signals.recv() => {
                stopping = true;
                cancel.send(signal);
            }
            () = keyboard.exit_request(), if !stopping => {
                info!("Waiting for the active task completion and exit");
                stopping = true;
            }
        }
    };
    let outcome = match result {
        Ok(output) => {
            if let Err(err) = print_output(&output) {
                error!("failed to print claude output: {err}");
            }
            if stopping {
                Outcome::Interrupted
            } else {
                Outcome::Exited(output.status)
            }
        }
        Err(err) => Outcome::Failed(err.into()),
    };
    (outcome, stopping)
}

fn print_output(output: &Output) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(&output.stdout)?;
    stdout.flush()?;
    let mut stderr = io::stderr().lock();
    stderr.write_all(&output.stderr)?;
    stderr.flush()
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

struct Signals {
    interrupts: Signal,
    terminations: Signal,
}

impl Signals {
    fn new() -> io::Result<Self> {
        Ok(Signals {
            interrupts: unix::signal(SignalKind::interrupt())?,
            terminations: unix::signal(SignalKind::terminate())?,
        })
    }

    async fn recv(&mut self) -> CancelSignal {
        tokio::select! {
            Some(()) = self.interrupts.recv() => CancelSignal::Interrupt,
            Some(()) = self.terminations.recv() => CancelSignal::Terminate,
        }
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
    target: &StepRef<'_>,
    outcome: &Outcome,
) -> NextState {
    let mut passed_steps = passed_steps.to_vec();
    if matches!(outcome, Outcome::Interrupted) {
        return NextState {
            status: TaskStatus::Active,
            target_step: target.name.to_owned(),
            passed_steps,
        };
    }
    if !outcome.succeeded() {
        return NextState {
            status: TaskStatus::Draft,
            target_step: target.name.to_owned(),
            passed_steps,
        };
    }
    if !passed_steps.iter().any(|s| s == step_name) {
        passed_steps.push(step_name.to_owned());
    }
    let (status, target_step) = match target.on_complete {
        _ if step_name != target.name => (TaskStatus::Active, target.name.to_owned()),
        Some(next) => (TaskStatus::Active, next.to_owned()),
        None => (TaskStatus::Finished, target.name.to_owned()),
    };
    NextState {
        status,
        target_step,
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

    fn step_ref<'a>(name: &'a str, on_complete: Option<&'a str>) -> StepRef<'a> {
        StepRef {
            name,
            prompt: "Hi",
            model: Model::default(),
            effort: Effort::default(),
            on_complete,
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
        for on_complete in [Some("review"), None] {
            let target = step_ref("write_code", on_complete);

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
    }

    #[test]
    fn target_success_moves_task_to_on_complete_step() {
        let target = step_ref("greeting", Some("farewell"));

        assert_eq!(
            next_state(&names(&["prepare"]), target.name, &target, &success()),
            state(TaskStatus::Active, "farewell", &["prepare", "greeting"])
        );
    }

    #[test]
    fn target_success_on_last_step_finishes_task() {
        let target = step_ref("greeting", None);

        assert_eq!(
            next_state(&[], target.name, &target, &success()),
            state(TaskStatus::Finished, "greeting", &["greeting"])
        );
    }

    #[test]
    fn success_does_not_pass_a_step_twice() {
        let target = step_ref("greeting", None);
        let passed = names(&["greeting", "prepare"]);

        assert_eq!(
            next_state(&passed, target.name, &target, &success()),
            state(TaskStatus::Finished, "greeting", &["greeting", "prepare"])
        );
    }

    #[test]
    fn failure_drafts_task_keeping_target_and_passed_steps() {
        let passed = names(&["create_worktree"]);
        for on_complete in [Some("farewell"), None] {
            let target = step_ref("greeting", on_complete);
            for running in ["prepare", target.name] {
                for outcome in failures() {
                    assert_eq!(
                        next_state(&passed, running, &target, &outcome),
                        state(TaskStatus::Draft, "greeting", &["create_worktree"]),
                        "{running} {outcome}"
                    );
                }
            }
        }
    }

    #[test]
    fn interrupted_keeps_task_active_without_touching_passed_steps() {
        let passed = names(&["create_worktree"]);
        let target = step_ref("greeting", Some("farewell"));

        for running in ["prepare", target.name] {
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
