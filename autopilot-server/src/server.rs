use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::pin::pin;
use std::time::Duration;

use anyhow::Context;
use autopilot_common::{ProjectFilter, Task, TaskFilter, TaskStatus, TaskUpdate};
use autopilot_executor::{CancelSignal, Executor, ExitStatus, Output, Request};
use autopilot_storage::{Storage, StorageError};
use autopilot_workflow::{Step, Workflow};
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior};
use serde_json::{Map, Value};
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::keyboard::Keyboard;
use crate::metadata::TaskMetadata;

pub struct Server {
    workflow: Workflow,
    storage: Storage,
    interval: Duration,
    templates: Templates,
}

struct Job<'a> {
    task: Task,
    step: &'a Step,
    dir: Option<PathBuf>,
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
                    if self.run_job(job, &mut signals, &mut keyboard).await {
                        break;
                    }
                    continue;
                }
                Ok(None) => {}
                Err(err) => eprintln!("error: failed to read tasks: {err:#}"),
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
        let Some((task, step)) = tasks.into_iter().find_map(|task| {
            let step = self.step(task.step.as_deref()?)?;
            Some((task, step))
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
        Ok(Some(Job {
            task,
            step,
            dir: project.directory.map(PathBuf::from),
        }))
    }

    fn step(&self, name: &str) -> Option<&Step> {
        self.workflow.steps.iter().find(|step| step.name == name)
    }

    async fn run_job(&self, job: Job<'_>, signals: &mut Signals, keyboard: &mut Keyboard) -> bool {
        let Job { task, step, dir } = job;
        eprintln!("task {}: running step '{}'", task.id, step.name);
        let (outcome, stopping) = match self.request(step, task.metadata.as_ref(), dir) {
            Ok(request) => execute(request, signals, keyboard).await,
            Err(err) => (Outcome::Failed(err), false),
        };
        self.update(&task, step, &outcome).await;
        stopping
    }

    fn request(
        &self,
        step: &Step,
        metadata: Option<&Value>,
        dir: Option<PathBuf>,
    ) -> anyhow::Result<Request> {
        let metadata = TaskMetadata::parse(metadata, &self.workflow)?;
        let prompt = self
            .templates
            .render(&step.prompt, &metadata.variables)
            .context("failed to render prompt")?;
        Ok(Request {
            prompt,
            model: metadata.model(step),
            effort: metadata.effort(step),
            dir,
        })
    }

    async fn update(&self, task: &Task, step: &Step, outcome: &Outcome) {
        let (status, next_step) = next_state(step, outcome);
        let update = TaskUpdate {
            id: task.id,
            status: Some(status),
            step: Some(next_step),
            ..TaskUpdate::default()
        };
        match self.storage.update_task(update).await {
            Ok(task) => eprintln!(
                "task {}: {outcome}, now {} on step '{}'",
                task.id,
                task.status,
                task.step.as_deref().unwrap_or_default()
            ),
            Err(err) => eprintln!(
                "error: task {}: {outcome}, failed to update the task: {:#}",
                task.id,
                anyhow::Error::new(err)
            ),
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
                eprintln!("Waiting for the active task completion and exit");
                stopping = true;
            }
        }
    };
    let outcome = match result {
        Ok(output) => {
            if let Err(err) = print_output(&output) {
                eprintln!("error: failed to print claude output: {err}");
            }
            Outcome::Exited(output.status)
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
        variables: &Map<String, Value>,
    ) -> Result<String, minijinja::Error> {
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
            interrupts: signal(SignalKind::interrupt())?,
            terminations: signal(SignalKind::terminate())?,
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
            Outcome::Failed(err) => write!(f, "{err:#}"),
        }
    }
}

fn next_state(step: &Step, outcome: &Outcome) -> (TaskStatus, String) {
    match &step.on_complete {
        Some(next) if outcome.succeeded() => (TaskStatus::Active, next.clone()),
        None if outcome.succeeded() => (TaskStatus::Finished, step.name.clone()),
        _ => (TaskStatus::Draft, step.name.clone()),
    }
}

#[cfg(test)]
mod tests {
    use autopilot_common::{Effort, Model};
    use serde_json::json;

    use super::*;

    fn render(template: &str, metadata: Option<Value>) -> Result<String, minijinja::Error> {
        let workflow = Workflow {
            steps: vec![step(None)],
        };
        let metadata = TaskMetadata::parse(metadata.as_ref(), &workflow).unwrap();
        Templates::new().render(template, &metadata.variables)
    }

    fn step(on_complete: Option<&str>) -> Step {
        Step {
            name: "greeting".to_owned(),
            prompt: "Hi".to_owned(),
            model: Model::default(),
            effort: Effort::default(),
            on_complete: on_complete.map(str::to_owned),
        }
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
    fn success_moves_task_to_on_complete_step() {
        let outcome = Outcome::Exited(ExitStatus::Code(0));

        assert_eq!(
            next_state(&step(Some("farewell")), &outcome),
            (TaskStatus::Active, "farewell".to_owned())
        );
    }

    #[test]
    fn success_on_last_step_finishes_task() {
        let outcome = Outcome::Exited(ExitStatus::Code(0));

        assert_eq!(
            next_state(&step(None), &outcome),
            (TaskStatus::Finished, "greeting".to_owned())
        );
    }

    #[test]
    fn failure_keeps_step_and_drafts_task() {
        for on_complete in [Some("farewell"), None] {
            for outcome in failures() {
                assert_eq!(
                    next_state(&step(on_complete), &outcome),
                    (TaskStatus::Draft, "greeting".to_owned()),
                    "{outcome}"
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
