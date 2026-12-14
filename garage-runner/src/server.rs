use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::{self, Arc};
use std::time::Duration;

use anyhow::{Context, anyhow};
use chrono::{TimeDelta, Utc};
use garage_common::{
    Agent, AgentPropertyError, ProjectFilter, PropertyKey, RESERVED_PROPERTY, SetPropertyError,
    Task, TaskFilter, TaskStatus, set_properties,
};
use garage_executor::{
    ClaudeRequest, CodexRequest, CommandRequest, Executor, ExitStatus, Line, Output, Request,
};
use garage_storage::{SaveStepResult, StepResultUpdate, Storage, StorageError};
use garage_workflow::{OutputProperty, Step, StepExecutor, Workflow};
use minijinja::value::{Serde, ValueKind};
use minijinja::{Environment, UndefinedBehavior};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedReceiver;
use tracing::{Instrument, error, info, warn};

use crate::logging::{self, CMD_STDERR_TARGET, CMD_STDOUT_TARGET, TOOL_TARGET};
use crate::output::{self, OutputError, StepOutput, StepResult, Summary};
use crate::pool::{ReloadResult, Shutdown, StopRequester, Worker};
use crate::progress::{ClaudeProgress, CodexProgress, Progress, Report};
use crate::properties as task_properties;
use crate::queues::{QueueLocks, Queues};
use crate::step_run::{Condition, Next, StepRun, Unit};
use crate::target_directory;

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
    open_runs: sync::Mutex<HashSet<i64>>,
    running_units: sync::Mutex<HashMap<i64, RunningUnit>>,
}

pub struct Job {
    task: Task,
    run: StepRun,
    dir: PathBuf,
    first: Action,
}

enum Action {
    Process {
        unit: Unit,
        request: Request,
        locks: QueueLocks,
    },
    Postpone(Unit),
    Invalid(Unit, TaskStatus, anyhow::Error),
    Group(Unit),
    Skipped(Unit, String),
    ConditionFailed(Unit, String, anyhow::Error),
    Finished,
}

struct RunningUnit {
    unit: Unit,
    _locks: Option<QueueLocks>,
}

struct Rendered {
    request: Request,
    queues: BTreeSet<String>,
    target: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunState {
    Ended,
    Open,
}

impl Server {
    pub fn new(workflow: Workflow, workflow_path: PathBuf, storage: Storage) -> Self {
        Self {
            workflow: sync::Mutex::new(Arc::new(workflow)),
            workflow_path,
            storage,
            templates: Templates::new(),
            queues: Queues::default(),
            open_runs: sync::Mutex::new(HashSet::new()),
            running_units: sync::Mutex::new(HashMap::new()),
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
            let span = logging::task_span(task.id);
            if let Some(job) = self
                .prepare(task, target, &workflow, dir)
                .instrument(span)
                .await
            {
                jobs.push(job);
            }
        }
        Ok(jobs)
    }

    async fn prepare(
        &self,
        task: Task,
        target: &Step,
        workflow: &Arc<Workflow>,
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
        let mut run = StepRun::new(Arc::clone(workflow), task.id, target.name(), step.name());
        let label = task_label(task.id, task.name.as_deref());
        let first = loop {
            match self.next_action(&mut run, &task, &dir) {
                Action::Group(unit) => note_group(&mut run, &label, &unit),
                Action::Skipped(unit, expression) if unit.is_hook() => {
                    note_skipped(&mut run, &label, &unit, &expression);
                }
                Action::Postpone(_) => {
                    self.postpone(&task).await;
                    return None;
                }
                action => break action,
            }
        };
        Some(Job {
            task,
            run,
            dir,
            first,
        })
    }

    fn next_action(&self, run: &mut StepRun, task: &Task, dir: &Path) -> Action {
        let workflow = Arc::clone(run.workflow());
        let next = run.advance(|step| self.templates.check(step, task, &workflow));
        match next {
            Next::Start(unit) => {
                let step = run.step(&unit);
                let executor = step.executor().expect("a started step has an executor");
                match self
                    .templates
                    .render_step(task, step, executor, dir.to_owned(), &workflow)
                {
                    Ok(rendered) => self.check_start(unit, rendered, dir),
                    Err(err) => {
                        let unsupported = err
                            .downcast_ref::<AgentPropertyError>()
                            .is_some_and(AgentPropertyError::is_unsupported);
                        let status = if unsupported {
                            TaskStatus::Cancelled
                        } else {
                            unit.rejection_status()
                        };
                        Action::Invalid(unit, status, err)
                    }
                }
            }
            Next::Group(unit) => Action::Group(unit),
            Next::Skipped(unit, expression) => Action::Skipped(unit, expression),
            Next::ConditionFailed(unit, expression, error) => {
                Action::ConditionFailed(unit, expression, error)
            }
            Next::Finished => Action::Finished,
        }
    }

    fn check_start(&self, unit: Unit, rendered: Rendered, dir: &Path) -> Action {
        let Rendered {
            mut request,
            queues,
            target,
        } = rendered;
        if !is_directory(dir) {
            return Action::Postpone(unit);
        }
        if let Err(err) = target_directory::place(&mut request, target.as_ref(), dir) {
            return Action::Invalid(unit, TaskStatus::Cancelled, err.into());
        }
        match self.queues.try_lock(queues) {
            Some(locks) => Action::Process {
                unit,
                request,
                locks,
            },
            None => Action::Postpone(unit),
        }
    }

    fn begin(&self, run: &mut StepRun, label: &str) {
        let Some(deferred) = run.begin() else {
            return;
        };
        let first_step = self
            .open_runs
            .lock()
            .expect("open_runs lock")
            .insert(run.task_id());
        if first_step {
            info!("{label}: started, target step '{}'", run.target());
        }
        info!("{label}: {} started", run.main());
        for line in deferred {
            info!("{line}");
        }
    }

    fn set_running(&self, id: i64, unit: &Unit, locks: Option<QueueLocks>) {
        self.running_units
            .lock()
            .expect("running_units lock")
            .insert(
                id,
                RunningUnit {
                    unit: unit.clone(),
                    _locks: locks,
                },
            );
    }

    async fn drive(
        &self,
        task: &mut Task,
        run: &mut StepRun,
        dir: &Path,
        first: Action,
        shutdown: &mut Shutdown,
    ) -> RunState {
        let stop = shutdown.stop_requester();
        let mut action = first;
        loop {
            let label = task_label(task.id, task.name.as_deref());
            match action {
                Action::Group(unit) => note_group(run, &label, &unit),
                Action::Skipped(unit, expression) if unit.is_hook() => {
                    note_skipped(run, &label, &unit, &expression);
                }
                Action::Skipped(unit, expression) => {
                    self.begin(run, &label);
                    let skipped = format!("{unit} skipped: condition '{expression}' is false");
                    info!("{label}: {skipped}");
                    return self.save_pass(task, run, &skipped, &stop).await;
                }
                Action::Finished => {
                    self.begin(run, &label);
                    let finished = format!("{} finished: success", run.main());
                    return self.save_pass(task, run, &finished, &stop).await;
                }
                Action::Postpone(unit) => {
                    self.postpone(task).await;
                    info!("{label}: stopped, still ACTIVE: {unit} postponed");
                    return RunState::Ended;
                }
                Action::Invalid(unit, status, err) => {
                    self.begin(run, &label);
                    if unit.is_hook() {
                        info!("{label}: {unit} started");
                    }
                    let finished = format!(
                        "{unit} finished: {}",
                        garage_common::format_error(err.as_ref())
                    );
                    info!("{label}: {finished}");
                    return self
                        .save_failure(task, &unit, status, &finished, &stop)
                        .await;
                }
                Action::ConditionFailed(unit, expression, err) => {
                    self.begin(run, &label);
                    let failed = format!(
                        "{unit} condition '{expression}' failed: {}",
                        garage_common::format_error(err.as_ref())
                    );
                    info!("{label}: {failed}");
                    return self
                        .save_failure(task, &unit, unit.rejection_status(), &failed, &stop)
                        .await;
                }
                Action::Process {
                    unit,
                    request,
                    locks,
                } => {
                    if let Err(state) = self
                        .run_process(task, run, &unit, request, locks, shutdown)
                        .await
                    {
                        return state;
                    }
                }
            }
            action = self.next_action(run, task, dir);
        }
    }

    async fn run_process(
        &self,
        task: &mut Task,
        run: &mut StepRun,
        unit: &Unit,
        request: Request,
        locks: QueueLocks,
        shutdown: &mut Shutdown,
    ) -> Result<(), RunState> {
        let label = task_label(task.id, task.name.as_deref());
        self.begin(run, &label);
        if shutdown.is_cancelled() || (shutdown.is_stopping() && !run.main_started()) {
            let stopped = if run.main_started() { unit } else { run.main() };
            info!("{label}: stopped, still ACTIVE: {stopped} interrupted");
            return Err(RunState::Ended);
        }
        let keeps_locks = !unit.is_hook() && run.step(unit).after().is_empty();
        let declared = run.step(unit).output_properties().to_vec();
        self.set_running(task.id, unit, Some(locks));
        if unit.is_hook() {
            info!("{label}: {unit} started");
        } else {
            run.mark_main_started();
        }
        let outcome = self
            .execute(&label, unit, request, &declared, shutdown)
            .await;
        if let Some(block) = outcome
            .summary()
            .and_then(|summary| logging::block(&format!("{label}: {unit} summary"), summary))
        {
            info!("{block}");
        }
        let finished = format!("{unit} finished: {outcome}");
        let stop = shutdown.stop_requester();
        match outcome.verdict() {
            Verdict::Passed => {
                if !keeps_locks {
                    self.set_running(task.id, run.main(), None);
                }
                let properties = outcome.into_properties();
                *task = if properties.is_empty() {
                    info!("{label}: {finished}");
                    self.refresh(task, unit, &finished, &stop).await?
                } else {
                    self.save_properties(task, unit, &properties, &finished, &stop)
                        .await?
                };
                Ok(())
            }
            Verdict::Failed => {
                info!("{label}: {finished}");
                Err(self
                    .save_failure(task, unit, TaskStatus::Cancelled, &finished, &stop)
                    .await)
            }
            Verdict::Kept => {
                info!("{label}: {finished}");
                Err(self.save_kept(task, unit, &outcome, &finished, &stop).await)
            }
        }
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
        unit: &Unit,
        request: Request,
        declared: &[OutputProperty],
        shutdown: &mut Shutdown,
    ) -> Outcome {
        let process = Process::of(&request);
        let mut executor = Executor::new(request);
        let mut progress = match process {
            Process::Claude => Some(Progress::Claude(ClaudeProgress::default())),
            Process::Codex => Some(Progress::Codex(CodexProgress::default())),
            Process::Cmd => None,
        };
        let mut lines = progress.is_some().then(|| executor.lines());
        let cancel = executor.cancel_handle();
        let mut execution = pin!(executor.run());
        let result = loop {
            tokio::select! {
                biased;
                result = &mut execution => break result,
                signal = shutdown.cancelled() => {
                    cancel.send(signal);
                }
                Some(line) = next_line(&mut lines) => log_progress(label, unit, &mut progress, &line),
            }
        };
        if let Some(lines) = &mut lines {
            while let Ok(line) = lines.try_recv() {
                log_progress(label, unit, &mut progress, &line);
            }
        }
        let output = match result {
            Ok(output) => output,
            Err(err) => return Outcome::Failed(err.into()),
        };
        if process == Process::Cmd {
            log_output(label, unit, &output);
        }
        if shutdown.is_cancelled() {
            return Outcome::Interrupted;
        }
        if output.status != ExitStatus::Code(0) {
            return Outcome::Exited(process, output.status);
        }
        if let Some(Progress::Codex(codex)) = &progress
            && let Some(error) = codex.turn_error()
        {
            return Outcome::TurnFailed(error.to_owned());
        }
        if declared.is_empty() {
            return Outcome::Exited(process, output.status);
        }
        let returned = match progress {
            Some(Progress::Claude(claude)) => claude
                .structured_output()
                .ok_or(OutputError::NoStructuredOutput)
                .and_then(|value| output::from_value(value, declared, Summary::Required)),
            Some(Progress::Codex(codex)) => {
                output::from_message(codex.final_message().as_deref(), declared)
            }
            None => output::from_stdout(&output.stdout, declared),
        };
        match returned {
            Ok(returned) => Outcome::Returned(returned),
            Err(err) => Outcome::InvalidOutput(err),
        }
    }

    async fn settle(
        &self,
        task: &Task,
        finished: &str,
        decide: impl Fn(&Task, &str) -> Option<StepResultUpdate>,
        stopper: &StopRequester,
    ) -> Option<SaveStepResult> {
        let label = task_label(task.id, task.name.as_deref());
        let mut delay = Duration::from_millis(100);
        for attempt in 1..=MAX_ATTEMPTS {
            match self
                .storage
                .save_step_result(task.id, |fresh, directory| decide(fresh, directory))
                .await
            {
                Ok(result) => return Some(result),
                Err(err) if attempt < MAX_ATTEMPTS => {
                    warn!(
                        "{label}: {finished}, failed to save (attempt {attempt}/{MAX_ATTEMPTS}): {}",
                        garage_common::format_error(&err)
                    );
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
                Err(err) => {
                    error!(
                        "{label}: {finished}, failed to save the result after {MAX_ATTEMPTS} attempts: {}",
                        garage_common::format_error(&err)
                    );
                    error!(
                        "server stopping: failed to save the result of {label}: {}",
                        garage_common::format_error(&err)
                    );
                    stopper.request_stop();
                }
            }
        }
        None
    }

    async fn refresh(
        &self,
        task: &Task,
        unit: &Unit,
        finished: &str,
        stopper: &StopRequester,
    ) -> Result<Task, RunState> {
        match self.settle(task, finished, |_, _| None, stopper).await {
            Some(SaveStepResult::Unchanged(fresh) | SaveStepResult::Saved(fresh))
                if fresh.status == TaskStatus::Active =>
            {
                Ok(fresh)
            }
            Some(SaveStepResult::Unchanged(fresh) | SaveStepResult::Saved(fresh)) => {
                log_status_changed(&fresh, unit);
                Err(RunState::Ended)
            }
            None => Err(RunState::Open),
        }
    }

    async fn save_properties(
        &self,
        task: &Task,
        unit: &Unit,
        properties: &[(PropertyKey, Value)],
        finished: &str,
        stopper: &StopRequester,
    ) -> Result<Task, RunState> {
        let conflict = sync::Mutex::new(None);
        let result = self
            .settle(
                task,
                finished,
                |fresh, directory| {
                    let values = properties.iter().map(|(key, value)| (key, value.clone()));
                    let saved = set_properties(fresh.properties.clone(), values, directory);
                    let (update, error) = match saved {
                        Ok(saved) => (
                            StepResultUpdate {
                                status: TaskStatus::Active,
                                passed_steps: fresh.passed_steps.clone(),
                                properties: Some(saved),
                            },
                            None,
                        ),
                        Err(err) => (
                            failed_state(&fresh.passed_steps, TaskStatus::Cancelled),
                            Some(err),
                        ),
                    };
                    *conflict.lock().expect("conflict lock") = error;
                    Some(update)
                },
                stopper,
            )
            .await;
        let conflict = conflict.into_inner().expect("conflict lock");
        let label = task_label(task.id, task.name.as_deref());
        match (result, conflict) {
            (None, _) => Err(RunState::Open),
            (Some(SaveStepResult::Saved(saved)), Some(err)) => {
                info!("{label}: {unit} finished: {}", Outcome::SaveFailed(err));
                info!("{label}: finished, now {}: {unit} failed", saved.status);
                Err(RunState::Ended)
            }
            (Some(SaveStepResult::Saved(fresh) | SaveStepResult::Unchanged(fresh)), _) => {
                info!("{label}: {finished}");
                if fresh.status == TaskStatus::Active {
                    Ok(fresh)
                } else {
                    log_status_changed(&fresh, unit);
                    Err(RunState::Ended)
                }
            }
        }
    }

    async fn save_pass(
        &self,
        task: &Task,
        run: &StepRun,
        finished: &str,
        stopper: &StopRequester,
    ) -> RunState {
        let main = run.main().step();
        let result = self
            .settle(
                task,
                finished,
                |fresh, _| {
                    let target = fresh.target_step.as_deref().unwrap_or("");
                    Some(passed_state(&fresh.passed_steps, main, target))
                },
                stopper,
            )
            .await;
        match result {
            Some(SaveStepResult::Saved(saved)) if saved.status == TaskStatus::Active => {
                RunState::Open
            }
            Some(SaveStepResult::Saved(saved)) => {
                let label = task_label(saved.id, saved.name.as_deref());
                let target = saved.target_step.as_deref().unwrap_or("");
                info!(
                    "{label}: finished, now {}: target step '{target}' passed",
                    saved.status
                );
                RunState::Ended
            }
            Some(SaveStepResult::Unchanged(fresh)) => {
                log_status_changed(&fresh, run.main());
                RunState::Ended
            }
            None => RunState::Open,
        }
    }

    async fn save_failure(
        &self,
        task: &Task,
        unit: &Unit,
        status: TaskStatus,
        finished: &str,
        stopper: &StopRequester,
    ) -> RunState {
        let result = self
            .settle(
                task,
                finished,
                |fresh, _| Some(failed_state(&fresh.passed_steps, status)),
                stopper,
            )
            .await;
        match result {
            Some(SaveStepResult::Saved(saved)) => {
                let label = task_label(saved.id, saved.name.as_deref());
                info!("{label}: finished, now {}: {unit} failed", saved.status);
                RunState::Ended
            }
            Some(SaveStepResult::Unchanged(fresh)) => {
                log_status_changed(&fresh, unit);
                RunState::Ended
            }
            None => RunState::Open,
        }
    }

    async fn save_kept(
        &self,
        task: &Task,
        unit: &Unit,
        outcome: &Outcome,
        finished: &str,
        stopper: &StopRequester,
    ) -> RunState {
        let Some(SaveStepResult::Unchanged(fresh) | SaveStepResult::Saved(fresh)) =
            self.settle(task, finished, |_, _| None, stopper).await
        else {
            return RunState::Open;
        };
        let label = task_label(fresh.id, fresh.name.as_deref());
        if fresh.status != TaskStatus::Active {
            log_status_changed(&fresh, unit);
        } else if let Outcome::Exited(Process::Cmd, ExitStatus::Signal(_)) = outcome {
            info!("{label}: stopped, still ACTIVE: {unit} killed by a signal, postponed");
            self.postpone(&fresh).await;
        } else {
            info!("{label}: stopped, still ACTIVE: {unit} interrupted");
        }
        RunState::Ended
    }

    async fn settle_crashed(&self, id: i64, stopper: &StopRequester) {
        let running = self
            .running_units
            .lock()
            .expect("running_units lock")
            .remove(&id);
        let unit = running.as_ref().map(|running| &running.unit);
        self.open_runs.lock().expect("open_runs lock").remove(&id);
        let status = unit.map_or(TaskStatus::Draft, Unit::rejection_status);
        match self
            .storage
            .save_step_result(id, |fresh, _| {
                Some(failed_state(&fresh.passed_steps, status))
            })
            .await
        {
            Ok(SaveStepResult::Saved(saved)) => {
                let label = task_label(id, saved.name.as_deref());
                if let Some(unit) = unit {
                    info!("{label}: {unit} crashed");
                    info!("{label}: finished, now {}: {unit} crashed", saved.status);
                } else {
                    info!("{label}: crashed, now {}", saved.status);
                }
            }
            Ok(SaveStepResult::Unchanged(task)) => {
                let label = task_label(id, task.name.as_deref());
                if let Some(unit) = unit {
                    info!("{label}: {unit} crashed");
                    log_status_changed(&task, unit);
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

async fn next_line(lines: &mut Option<UnboundedReceiver<Line>>) -> Option<Line> {
    match lines {
        Some(lines) => lines.recv().await,
        None => std::future::pending().await,
    }
}

fn log_progress(label: &str, unit: &Unit, progress: &mut Option<Progress>, line: &Line) {
    let Some(progress) = progress else {
        return;
    };
    for report in progress.read(line) {
        match report {
            Report::Message(text) => {
                if let Some(block) = logging::block(&format!("{label}: {unit}"), &text) {
                    info!("{block}");
                }
            }
            Report::Tool(text) => info!(target: TOOL_TARGET, "{label}: {unit} {text}"),
            Report::Line(text) => info!("{label}: {unit} {text}"),
        }
    }
}

fn log_output(label: &str, unit: &Unit, output: &Output) {
    if output.stdout.is_empty() && output.stderr.is_empty() {
        return;
    }
    info!("{label}: {unit} {} output", Process::Cmd.name());
    if !output.stdout.is_empty() {
        info!(target: CMD_STDOUT_TARGET, "{}", String::from_utf8_lossy(&output.stdout));
    }
    if !output.stderr.is_empty() {
        info!(target: CMD_STDERR_TARGET, "{}", String::from_utf8_lossy(&output.stderr));
    }
}

fn note_group(run: &mut StepRun, label: &str, unit: &Unit) {
    let mut lines = Vec::new();
    if unit.is_hook() {
        lines.push(format!("{label}: {unit} started"));
    }
    lines.push(format!("{label}: {unit} finished: success"));
    for line in lines {
        if let Some(line) = run.defer(line) {
            info!("{line}");
        }
    }
}

fn note_skipped(run: &mut StepRun, label: &str, unit: &Unit, expression: &str) {
    let line = format!("{label}: {unit} skipped: condition '{expression}' is false");
    if let Some(line) = run.defer(line) {
        info!("{line}");
    }
}

fn log_status_changed(fresh: &Task, unit: &Unit) {
    let label = task_label(fresh.id, fresh.name.as_deref());
    info!(
        "{label}: finished, now {}: status changed during {unit}",
        fresh.status
    );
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

    async fn run_job(&self, job: Job, mut shutdown: Shutdown) {
        let Job {
            mut task,
            mut run,
            dir,
            first,
        } = job;
        self.set_running(task.id, run.main(), None);
        let span = logging::task_span(task.id);
        let state = self
            .drive(&mut task, &mut run, &dir, first, &mut shutdown)
            .instrument(span)
            .await;
        if state == RunState::Ended {
            self.open_runs
                .lock()
                .expect("open_runs lock")
                .remove(&task.id);
        }
        self.running_units
            .lock()
            .expect("running_units lock")
            .remove(&task.id);
    }

    async fn job_crashed(&self, id: i64, stop: StopRequester) {
        self.settle_crashed(id, &stop)
            .instrument(logging::task_span(id))
            .await;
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

    fn context(task: &Task, properties: &Map<String, Value>) -> Map<String, Value> {
        let mut variables = properties.clone();
        variables.insert(
            RESERVED_PROPERTY.to_owned(),
            json!({"task_id": task.id, "project_id": task.project_id}),
        );
        variables
    }

    fn render(
        &self,
        template: &str,
        task: &Task,
        properties: &Map<String, Value>,
    ) -> Result<String, minijinja::Error> {
        self.0
            .render_str(template, Serde(Self::context(task, properties)))
    }

    fn evaluate(
        &self,
        expression: &str,
        task: &Task,
        properties: &Map<String, Value>,
    ) -> anyhow::Result<bool> {
        let compiled = self.0.compile_expression_owned(expression.to_owned())?;
        let value = compiled.eval(Serde(Self::context(task, properties)))?;
        if value.kind() == ValueKind::Bool {
            Ok(value.is_true())
        } else {
            Err(anyhow!("expected a boolean, got {}", value_repr(&value)))
        }
    }

    fn check(&self, step: &Step, task: &Task, workflow: &Workflow) -> Condition {
        if step.when().is_empty() {
            return Condition::Met;
        }
        let variables = task_properties::variables(task.properties.as_ref(), workflow);
        for expression in step.when() {
            match self.evaluate(expression, task, &variables) {
                Ok(true) => {}
                Ok(false) => return Condition::Unmet(expression.clone()),
                Err(err) => return Condition::Failed(expression.clone(), err),
            }
        }
        Condition::Met
    }

    fn render_step(
        &self,
        task: &Task,
        step: &Step,
        executor: &StepExecutor,
        dir: PathBuf,
        workflow: &Workflow,
    ) -> anyhow::Result<Rendered> {
        let variables = task_properties::variables(task.properties.as_ref(), workflow);
        let declared = step.output_properties();
        let request = match executor {
            StepExecutor::Claude(claude) => {
                let overrides = task_properties::overrides(
                    task.properties.as_ref(),
                    step.name(),
                    Agent::Claude,
                )?;
                let prompt = self
                    .render(claude.prompt(), task, &variables)
                    .context("failed to render prompt")?;
                Request::Claude(ClaudeRequest {
                    prompt,
                    model: overrides.model.unwrap_or_else(|| claude.model().clone()),
                    effort: overrides.effort.unwrap_or_else(|| claude.effort().clone()),
                    permission_mode: claude.permission_mode().clone(),
                    dir,
                    worktree: None,
                    json_schema: (!declared.is_empty())
                        .then(|| output::schema(declared).to_string()),
                })
            }
            StepExecutor::Codex(codex) => {
                let overrides = task_properties::overrides(
                    task.properties.as_ref(),
                    step.name(),
                    Agent::Codex,
                )?;
                let prompt = self
                    .render(codex.prompt(), task, &variables)
                    .context("failed to render prompt")?;
                Request::Codex(CodexRequest {
                    prompt,
                    model: overrides.model.or_else(|| codex.model().cloned()),
                    effort: overrides.effort.or_else(|| codex.effort().cloned()),
                    sandbox: codex.sandbox().clone(),
                    dir,
                    output_schema: (!declared.is_empty())
                        .then(|| output::strict_schema(declared).to_string()),
                })
            }
            StepExecutor::Cmd(cmd) => {
                let command = self
                    .render(cmd.cmd(), task, &variables)
                    .context("failed to render cmd")?;
                Request::Command(CommandRequest { command, dir })
            }
        };
        let mut queues = BTreeSet::new();
        for queue in step.queues() {
            let name = self.render(queue, task, &variables).with_context(|| {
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
        let target = target_directory::read(&variables);
        Ok(Rendered {
            request,
            queues,
            target,
        })
    }
}

fn value_repr(value: &minijinja::Value) -> String {
    match value.kind() {
        ValueKind::None | ValueKind::Undefined => value.kind().to_string(),
        ValueKind::String => format!("string '{value}'"),
        kind => format!("{kind} {value}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Process {
    Claude,
    Codex,
    Cmd,
}

impl Process {
    fn of(request: &Request) -> Self {
        match request {
            Request::Claude(_) => Self::Claude,
            Request::Codex(_) => Self::Codex,
            Request::Command(_) => Self::Cmd,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cmd => "cmd",
        }
    }
}

#[derive(Debug)]
enum Outcome {
    Exited(Process, ExitStatus),
    TurnFailed(String),
    Returned(StepOutput),
    InvalidOutput(OutputError),
    SaveFailed(SetPropertyError),
    Interrupted,
    Failed(anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Passed,
    Failed,
    Kept,
}

impl Outcome {
    fn verdict(&self) -> Verdict {
        match self {
            Self::Exited(_, ExitStatus::Code(0))
            | Self::Returned(StepOutput {
                result: StepResult::Success(_),
                ..
            }) => Verdict::Passed,
            Self::Interrupted | Self::Exited(Process::Cmd, ExitStatus::Signal(_)) => Verdict::Kept,
            Self::Exited(..)
            | Self::TurnFailed(_)
            | Self::Returned(_)
            | Self::InvalidOutput(_)
            | Self::SaveFailed(_)
            | Self::Failed(..) => Verdict::Failed,
        }
    }

    fn summary(&self) -> Option<&str> {
        match self {
            Self::Returned(output) => output.summary.as_deref(),
            _ => None,
        }
    }

    fn into_properties(self) -> Vec<(PropertyKey, Value)> {
        match self {
            Self::Returned(StepOutput {
                result: StepResult::Success(properties),
                ..
            }) => properties,
            _ => Vec::new(),
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exited(_, ExitStatus::Code(0))
            | Self::Returned(StepOutput {
                result: StepResult::Success(_),
                ..
            }) => f.write_str("success"),
            Self::Exited(_, ExitStatus::Code(code)) => write!(f, "exit code {code}"),
            Self::Exited(_, ExitStatus::Signal(signal)) => write!(f, "signal {signal}"),
            Self::Exited(_, ExitStatus::Unknown) => f.write_str("unknown exit status"),
            Self::TurnFailed(error) => write!(f, "turn failed: {error}"),
            Self::Returned(_) => f.write_str("failed result"),
            Self::InvalidOutput(err) => write!(f, "invalid output: {err}"),
            Self::SaveFailed(err) => write!(f, "failed to save properties: {err}"),
            Self::Interrupted => f.write_str("interrupted"),
            Self::Failed(err) => f.write_str(&garage_common::format_error(err.as_ref())),
        }
    }
}

fn passed_state(passed_steps: &[String], step_name: &str, target_step: &str) -> StepResultUpdate {
    let mut passed_steps = passed_steps.to_vec();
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
        properties: None,
    }
}

fn failed_state(passed_steps: &[String], status: TaskStatus) -> StepResultUpdate {
    StepResultUpdate {
        status,
        passed_steps: passed_steps.to_vec(),
        properties: None,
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
        let toml = format!("{defaults}\n[[steps]]\nname = \"greeting\"\nclaude.prompt = \"Hi\"\n");
        let workflow = Workflow::from_toml_str(&toml).unwrap();
        let task = task("greeting", properties);
        let variables = task_properties::variables(task.properties.as_ref(), &workflow);
        Templates::new().render(template, &task, &variables)
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    }

    fn result(status: TaskStatus, passed_steps: &[&str]) -> StepResultUpdate {
        StepResultUpdate {
            status,
            passed_steps: names(passed_steps),
            properties: None,
        }
    }

    fn failures() -> [Outcome; 8] {
        [
            Outcome::Exited(Process::Claude, ExitStatus::Code(3)),
            Outcome::Exited(Process::Claude, ExitStatus::Code(-1)),
            Outcome::Exited(Process::Claude, ExitStatus::Signal(libc::SIGINT)),
            Outcome::Exited(Process::Claude, ExitStatus::Unknown),
            Outcome::Exited(Process::Cmd, ExitStatus::Code(3)),
            Outcome::Exited(Process::Cmd, ExitStatus::Code(-1)),
            Outcome::Exited(Process::Cmd, ExitStatus::Unknown),
            Outcome::Failed(anyhow!("failed to start /bin/sh")),
        ]
    }

    fn task(target_step: &str, properties: Option<Value>) -> Task {
        Task {
            id: 42,
            project_id: 7,
            name: None,
            status: TaskStatus::Active,
            target_step: Some(target_step.to_owned()),
            passed_steps: Vec::new(),
            properties,
            created_at: DateTime::default(),
            updated_at: DateTime::default(),
            next_process_at: DateTime::default(),
        }
    }

    fn render_step(toml: &str, step_name: &str, task: &Task) -> anyhow::Result<Rendered> {
        let workflow = Workflow::from_toml_str(toml).unwrap();
        let step = workflow.step(step_name).unwrap();
        let executor = step.executor().expect("a step with an executor");
        Templates::new().render_step(task, step, executor, PathBuf::from("/work"), &workflow)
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
            "Review {{ repo.branch }}",
            Some(json!({"repo": {"branch": "feat-x"}})),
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
            ("{{ repo.branch }}", json!({"repo": {}})),
            ("{{ repo.branch }}", json!({"repo": "main"})),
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
            "claude": {"model": "t1"},
            "codex": {"effort": "low"},
            "model": "claude-fable-5-1",
            "effort": "low",
            "name": "Alice",
            "greeting": {"claude": {"effort": "max"}, "codex": {}, "model": "x", "effort": "max", "tone": "warm"},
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
            "{{ claude }}",
            "{{ codex }}",
            "{{ greeting.claude }}",
            "{{ greeting.codex }}",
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

    const DEFAULTS: &str = "[properties]\nclaude.model = \"claude-opus-4-6\"\ncodex.effort = \"low\"\ngit_base_branch = \"origin/main\"\n\n[properties.repo]\nremote = \"origin\"\nbase_branch = \"origin/main\"\n";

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
            "{{ repo.base_branch }} {{ repo.remote }} {{ repo.branch }}",
            Some(json!({"repo": {"base_branch": "origin/dev", "branch": "feature"}})),
            DEFAULTS,
        );

        assert_eq!(rendered.unwrap(), "origin/dev origin feature");
    }

    #[test]
    fn task_value_that_is_not_an_object_hides_nested_defaults() {
        let err =
            render_with_defaults("{{ repo.remote }}", Some(json!({"repo": "none"})), DEFAULTS)
                .unwrap_err();

        assert_eq!(err.kind(), minijinja::ErrorKind::UndefinedError);
    }

    #[test]
    fn default_executor_settings_are_not_template_variables() {
        for template in ["{{ claude.model }}", "{{ codex.effort }}", "{{ claude }}"] {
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
            "{defaults}\n[[steps]]\nname = \"run_tests\"\nclaude.prompt = \"Run\"\nqueues = {queues}\n"
        );
        let rendered = render_step(&toml, "run_tests", &task("run_tests", properties))?;
        Ok(rendered.queues.into_iter().collect())
    }

    #[test]
    fn step_without_queues_renders_none() {
        assert_eq!(render_queues("[]", None, "").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn renders_queues_with_task_properties_and_the_garage_object() {
        let rendered = render_queues(
            r#"["tests", "{{ repo.worktree }}-code", "task-{{ garage.task_id }}"]"#,
            Some(json!({"repo": {"worktree": "w1"}})),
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
        let toml = "[[steps]]\nname = \"run_tests\"\nclaude.prompt = \"{{ a }}\"\nqueues = [\"{{ b }}\"]\n";

        let Err(err) = render_step(toml, "run_tests", &task("run_tests", None)) else {
            panic!("expected a render failure");
        };

        assert_eq!(err.to_string(), "failed to render prompt");
    }

    const CMD_WORKFLOW: &str = "[properties]\ngit_base_branch = \"origin/main\"\n\n[[steps]]\nname = \"checkout\"\nqueues = [\"{{ repo.target_branch }}-code\"]\n\n[steps.cmd]\ncmd = \"git checkout {{ repo.target_branch }} # {{ git_base_branch }} {{ garage.task_id }}\"\n";

    fn rendered_command(rendered: &Rendered) -> &CommandRequest {
        match &rendered.request {
            Request::Command(command) => command,
            request => panic!("expected a command, got {request:?}"),
        }
    }

    #[test]
    fn renders_cmd_with_task_properties_defaults_and_the_garage_object() {
        let rendered = render_step(
            CMD_WORKFLOW,
            "checkout",
            &task("checkout", Some(json!({"repo": {"target_branch": "dev"}}))),
        )
        .unwrap();

        assert_eq!(
            rendered_command(&rendered),
            &CommandRequest {
                command: "git checkout dev # origin/main 42".to_owned(),
                dir: PathBuf::from("/work"),
            }
        );
        assert_eq!(
            rendered.queues.into_iter().collect::<Vec<_>>(),
            ["dev-code"]
        );
    }

    #[test]
    fn inserts_rendered_values_into_cmd_unescaped() {
        let toml = "[[steps]]\nname = \"say\"\n\n[steps.cmd]\ncmd = \"echo {{ text }}\"\n";
        let text = "'quoted' \"$HOME\" ; rm -rf <none> & done";

        let rendered =
            render_step(toml, "say", &task("say", Some(json!({ "text": text })))).unwrap();

        assert_eq!(rendered_command(&rendered).command, format!("echo {text}"));
    }

    #[test]
    fn cmd_ignores_invalid_overrides_and_git_worktree() {
        let properties = json!({
            "repo": {"target_branch": "dev"},
            "model": " ",
            "effort": "extreme",
            "git_worktree": "-x",
            "checkout": {"model": 5, "effort": "HIGH"},
        });

        let rendered = render_step(
            CMD_WORKFLOW,
            "checkout",
            &task("checkout", Some(properties)),
        )
        .unwrap();

        assert_eq!(
            rendered_command(&rendered).command,
            "git checkout dev # origin/main 42"
        );
    }

    #[test]
    fn rendered_steps_carry_the_merged_target_worktree_as_written() {
        let toml = "[properties]\ngit = { target_worktree = \"../wt\" }\n\n[[steps]]\nname = \"code\"\nclaude.prompt = \"In {{ git.target_worktree }}\"\n\n[[steps]]\nname = \"test\"\ncmd.cmd = \"cd {{ git.target_worktree }}\"\n";
        for (properties, target) in [
            (None, "../wt"),
            (Some(json!({"git": {}})), "../wt"),
            (
                Some(json!({"git": {"target_worktree": "/work/own"}})),
                "/work/own",
            ),
        ] {
            let task = task("code", properties.clone());
            let code = render_step(toml, "code", &task).unwrap();
            let test = render_step(toml, "test", &task).unwrap();

            assert_eq!(code.target, Some(json!(target)), "{properties:?}");
            assert_eq!(test.target, Some(json!(target)), "{properties:?}");
            let Request::Claude(claude) = &code.request else {
                panic!("expected a claude request");
            };
            assert_eq!(claude.prompt, format!("In {target}"));
            assert_eq!(claude.dir, PathBuf::from("/work"));
            assert_eq!(claude.worktree, None);
            assert_eq!(rendered_command(&test).command, format!("cd {target}"));
        }
    }

    #[test]
    fn claude_step_ignores_git_worktree() {
        let toml = "[[steps]]\nname = \"code\"\nclaude.prompt = \"{{ git_worktree }}\"\n";
        for worktree in ["feat-x", "-x"] {
            let rendered = render_step(
                toml,
                "code",
                &task("code", Some(json!({ "git_worktree": worktree }))),
            )
            .unwrap();

            let Request::Claude(claude) = &rendered.request else {
                panic!("expected a claude request");
            };
            assert_eq!(claude.prompt, worktree);
            assert_eq!(claude.worktree, None);
            assert_eq!(rendered.target, None);
        }
    }

    #[test]
    fn missing_cmd_variable_fails_before_queues() {
        let Err(err) = render_step(CMD_WORKFLOW, "checkout", &task("checkout", Some(json!({}))))
        else {
            panic!("expected a render failure");
        };

        assert_eq!(err.to_string(), "failed to render cmd");
    }

    #[test]
    fn claude_step_still_fails_on_invalid_overrides() {
        let toml = "[[steps]]\nname = \"prd\"\n\n[steps.claude]\nprompt = \"Hi\"\n";

        let Err(err) = render_step(
            toml,
            "prd",
            &task("prd", Some(json!({"prd": {"claude": {"effort": ""}}}))),
        ) else {
            panic!("expected an override failure");
        };

        assert_eq!(
            err.to_string(),
            r#"invalid 'prd.claude.effort': expected a non-blank string, got """#
        );
        assert!(
            !err.downcast_ref::<AgentPropertyError>()
                .unwrap()
                .is_unsupported()
        );
    }

    #[test]
    fn flat_settings_fail_the_agent_step_as_unsupported() {
        let toml = "[[steps]]\nname = \"prd\"\nclaude.prompt = \"Hi\"\n\n[[steps]]\nname = \"implement\"\ncodex.prompt = \"Hi\"\n\n[[steps]]\nname = \"test\"\ncmd.cmd = \"true\"\n";
        for (step, properties, message) in [
            (
                "prd",
                json!({"model": "x"}),
                "'model' is no longer supported, use 'claude.model'",
            ),
            (
                "prd",
                json!({"prd": {"model": "x"}}),
                "'prd.model' is no longer supported, use 'prd.claude.model'",
            ),
            (
                "implement",
                json!({"effort": "low"}),
                "'effort' is no longer supported, use 'codex.effort'",
            ),
        ] {
            let Err(err) = render_step(toml, step, &task(step, Some(properties.clone()))) else {
                panic!("expected an unsupported setting failure");
            };

            assert_eq!(err.to_string(), message, "{properties}");
            assert!(
                err.downcast_ref::<AgentPropertyError>()
                    .unwrap()
                    .is_unsupported()
            );
            assert!(
                render_step(toml, "test", &task("test", Some(properties))).is_ok(),
                "a cmd step is not affected"
            );
        }
    }

    #[test]
    fn claude_step_uses_default_model_and_task_effort_override() {
        let toml = "[properties]\nclaude.model = \"m\"\n\n[[steps]]\nname = \"prd\"\n\n[steps.claude]\nprompt = \"Hi\"\n";

        let rendered = render_step(
            toml,
            "prd",
            &task("prd", Some(json!({"claude": {"effort": "turbo"}}))),
        )
        .unwrap();

        let Request::Claude(request) = rendered.request else {
            panic!("expected a claude request");
        };
        assert_eq!(request.model.as_str(), "m");
        assert_eq!(request.effort.as_str(), "turbo");
    }

    #[test]
    fn claude_model_resolves_from_the_step_override_down_to_the_step() {
        let toml = "[[steps]]\nname = \"review\"\nclaude.prompt = \"Hi\"\nclaude.model = \"s1\"\nclaude.effort = \"Max\"\n";
        for (properties, model) in [
            (json!({}), "s1"),
            (json!({"claude": {"model": "t1"}}), "t1"),
            (
                json!({"claude": {"model": "t1"}, "review": {"claude": {"model": "r1"}}}),
                "r1",
            ),
            (json!({"review": {"codex": {"model": ""}}}), "s1"),
        ] {
            let rendered =
                render_step(toml, "review", &task("review", Some(properties.clone()))).unwrap();

            let Request::Claude(request) = rendered.request else {
                panic!("expected a claude request");
            };
            assert_eq!(request.model.as_str(), model, "{properties}");
            assert_eq!(request.effort.as_str(), "Max", "{properties}");
        }
    }

    fn codex_request(toml: &str, step: &str, properties: Value) -> CodexRequest {
        let rendered = render_step(toml, step, &task(step, Some(properties))).unwrap();
        match rendered.request {
            Request::Codex(request) => request,
            request => panic!("expected a codex request, got {request:?}"),
        }
    }

    fn codex_settings(request: &CodexRequest) -> (Option<&str>, Option<&str>) {
        (
            request.model.as_ref().map(garage_common::Model::as_str),
            request.effort.as_ref().map(garage_common::Effort::as_str),
        )
    }

    #[test]
    fn codex_step_renders_its_prompt_with_task_properties_and_defaults() {
        let toml = "[properties]\ngit_base_branch = \"origin/main\"\n\n[[steps]]\nname = \"implement\"\nqueues = [\"{{ repo }}-code\"]\ncodex.prompt = \"Implement {{ prd_path }} on {{ git_base_branch }} for task {{ garage.task_id }}\"\n";

        let rendered = render_step(
            toml,
            "implement",
            &task(
                "implement",
                Some(json!({"prd_path": "/p/prd.md", "repo": "app"})),
            ),
        )
        .unwrap();

        assert_eq!(
            rendered.request,
            Request::Codex(CodexRequest {
                prompt: "Implement /p/prd.md on origin/main for task 42".to_owned(),
                model: None,
                effort: None,
                sandbox: garage_common::Sandbox::default(),
                dir: PathBuf::from("/work"),
                output_schema: None,
            })
        );
        assert_eq!(
            rendered.queues.into_iter().collect::<Vec<_>>(),
            ["app-code"]
        );
    }

    #[test]
    fn codex_settings_resolve_from_overrides_step_and_defaults() {
        let toml = "[properties]\ncodex.model = \"m1\"\ncodex.effort = \"high\"\nclaude.model = \"c1\"\n\n[[steps]]\nname = \"implement\"\ncodex.prompt = \"Hi\"\ncodex.model = \"s1\"\ncodex.sandbox = \"some-future-mode\"\n\n[[steps]]\nname = \"plain\"\ncodex.prompt = \"Hi\"\n";

        let request = codex_request(toml, "implement", json!({}));
        assert_eq!(codex_settings(&request), (Some("s1"), Some("high")));
        assert_eq!(request.sandbox.as_str(), "some-future-mode");
        assert_eq!(
            codex_settings(&codex_request(
                toml,
                "implement",
                json!({"implement": {"codex": {"model": "m2"}}})
            )),
            (Some("m2"), Some("high"))
        );
        assert_eq!(
            codex_settings(&codex_request(
                toml,
                "plain",
                json!({"codex": {"effort": "low"}})
            )),
            (Some("m1"), Some("low"))
        );
        assert_eq!(
            codex_settings(&codex_request(
                toml,
                "plain",
                json!({"codex": {"model": "t1"}, "plain": {"codex": {"effort": "minimal"}}})
            )),
            (Some("t1"), Some("minimal"))
        );
    }

    #[test]
    fn codex_step_without_codex_settings_passes_no_model_or_effort() {
        let toml = "[properties]\nclaude.model = \"c1\"\nclaude.effort = \"low\"\n\n[[steps]]\nname = \"implement\"\ncodex.prompt = \"Hi\"\n";

        let request = codex_request(
            toml,
            "implement",
            json!({"claude": {"model": "t1", "effort": "low"}, "implement": {"claude": {"model": "x"}}}),
        );

        assert_eq!(codex_settings(&request), (None, None));
        assert_eq!(request.sandbox.as_str(), "workspace-write");
    }

    #[test]
    fn codex_step_with_output_properties_gets_a_strict_schema() {
        let toml = "[[steps]]\nname = \"implement\"\noutput_properties = [\"commit_sha\"]\ncodex.prompt = \"Hi\"\n";

        let request = codex_request(toml, "implement", json!({}));

        let schema: Value =
            serde_json::from_str(request.output_schema.as_deref().unwrap()).unwrap();
        assert_eq!(
            schema["required"],
            json!(["result", "summary", "properties"])
        );
        assert_eq!(
            schema["properties"]["properties"]["required"],
            json!(["commit_sha"])
        );
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(
            schema["properties"]["properties"]["additionalProperties"],
            json!(false)
        );
    }

    #[test]
    fn codex_step_fails_on_invalid_codex_overrides_only() {
        let toml = "[[steps]]\nname = \"implement\"\ncodex.prompt = \"Hi\"\n";

        let Err(err) = render_step(
            toml,
            "implement",
            &task(
                "implement",
                Some(json!({"implement": {"codex": {"model": " "}}})),
            ),
        ) else {
            panic!("expected an override failure");
        };

        assert_eq!(
            err.to_string(),
            r#"invalid 'implement.codex.model': expected a non-blank string, got " ""#
        );
        assert_eq!(
            codex_settings(&codex_request(
                toml,
                "implement",
                json!({"claude": "x", "implement": {"claude": {"model": ""}}})
            )),
            (None, None)
        );
    }

    #[test]
    fn executor_settings_are_missing_variables_in_codex_prompts() {
        let toml = "[properties]\ncodex.model = \"m1\"\n\n[[steps]]\nname = \"implement\"\ncodex.prompt = \"{{ codex.model }}\"\n";

        let Err(err) = render_step(toml, "implement", &task("implement", Some(json!({})))) else {
            panic!("expected a render failure");
        };

        assert_eq!(err.to_string(), "failed to render prompt");
    }

    #[test]
    fn failed_codex_turn_fails_the_step() {
        let outcome = Outcome::TurnFailed("model 'm9' is not supported".to_owned());

        assert_eq!(outcome.verdict(), Verdict::Failed);
        assert_eq!(
            outcome.to_string(),
            "turn failed: model 'm9' is not supported"
        );
        assert_eq!(
            Outcome::Exited(Process::Codex, ExitStatus::Signal(libc::SIGTERM)).verdict(),
            Verdict::Failed
        );
        assert_eq!(Process::Codex.name(), "codex");
    }

    #[test]
    fn claude_step_uses_its_own_permission_mode_whatever_the_properties() {
        let toml = "[properties]\npermission_mode = \"dontAsk\"\n\n[[steps]]\nname = \"prd\"\n\n[steps.claude]\nprompt = \"Hi\"\npermission_mode = \"acceptEdits\"\n\n[[steps]]\nname = \"code\"\n\n[steps.claude]\nprompt = \"Hi\"\n";
        let properties = json!({
            "permission_mode": "plan",
            "prd": {"permission_mode": "plan"},
            "code": {"permission_mode": "plan"},
        });

        for (step, expected) in [("prd", "acceptEdits"), ("code", "auto")] {
            let rendered = render_step(toml, step, &task(step, Some(properties.clone()))).unwrap();

            let Request::Claude(request) = rendered.request else {
                panic!("expected a claude request");
            };
            assert_eq!(request.permission_mode.as_str(), expected, "{step}");
        }
    }

    #[test]
    fn dependency_success_passes_it_and_stays_active() {
        assert_eq!(
            passed_state(
                &names(&["create_worktree"]),
                "checkout_branch",
                "write_code"
            ),
            result(TaskStatus::Active, &["create_worktree", "checkout_branch"])
        );
    }

    #[test]
    fn target_success_finishes_task() {
        assert_eq!(
            passed_state(&[], "greeting", "greeting"),
            result(TaskStatus::Finished, &["greeting"])
        );
    }

    #[test]
    fn success_does_not_pass_a_step_twice() {
        let passed = names(&["greeting", "prepare"]);

        assert_eq!(
            passed_state(&passed, "greeting", "greeting"),
            result(TaskStatus::Finished, &["greeting", "prepare"])
        );
    }

    #[test]
    fn failure_keeps_passed_steps() {
        let passed = names(&["create_worktree"]);
        for status in [TaskStatus::Draft, TaskStatus::Cancelled] {
            assert_eq!(
                failed_state(&passed, status),
                result(status, &["create_worktree"])
            );
        }
    }

    #[test]
    fn every_failed_process_fails_the_step() {
        for outcome in failures() {
            assert_eq!(outcome.verdict(), Verdict::Failed, "{outcome}");
        }
    }

    #[test]
    fn exit_code_zero_passes_the_step() {
        for process in [Process::Claude, Process::Cmd] {
            assert_eq!(
                Outcome::Exited(process, ExitStatus::Code(0)).verdict(),
                Verdict::Passed
            );
        }
    }

    #[test]
    fn interruption_and_cmd_killed_by_a_signal_keep_the_task() {
        for outcome in [
            Outcome::Interrupted,
            Outcome::Exited(Process::Cmd, ExitStatus::Signal(libc::SIGKILL)),
            Outcome::Exited(Process::Cmd, ExitStatus::Signal(libc::SIGTERM)),
        ] {
            assert_eq!(outcome.verdict(), Verdict::Kept, "{outcome}");
        }
    }

    fn returned(result: StepResult, summary: Option<&str>) -> Outcome {
        Outcome::Returned(StepOutput {
            result,
            summary: summary.map(str::to_owned),
        })
    }

    #[test]
    fn returned_output_decides_the_verdict() {
        let key: PropertyKey = "prd_path".parse().unwrap();
        let success = returned(
            StepResult::Success(vec![(key.clone(), json!("/p"))]),
            Some("Wrote the PRD."),
        );
        let failed = returned(StepResult::Failed, Some("The pull request does not exist."));

        assert_eq!(success.verdict(), Verdict::Passed);
        assert_eq!(success.summary(), Some("Wrote the PRD."));
        assert_eq!(success.to_string(), "success");
        assert_eq!(failed.verdict(), Verdict::Failed);
        assert_eq!(failed.summary(), Some("The pull request does not exist."));
        assert_eq!(failed.to_string(), "failed result");
        assert_eq!(failed.into_properties(), Vec::new());
        assert_eq!(success.into_properties(), vec![(key, json!("/p"))]);
    }

    #[test]
    fn invalid_output_and_failed_save_fail_the_step() {
        let invalid = Outcome::InvalidOutput(OutputError::MissingProperty("prd_path".to_owned()));
        let save = Outcome::SaveFailed(SetPropertyError::PropertyNotObject("review".to_owned()));

        assert_eq!(invalid.verdict(), Verdict::Failed);
        assert_eq!(
            invalid.to_string(),
            "invalid output: property 'prd_path' is missing"
        );
        assert_eq!(save.verdict(), Verdict::Failed);
        assert_eq!(
            save.to_string(),
            "failed to save properties: property 'review' is not a JSON object"
        );
        assert_eq!(invalid.summary(), None);
    }

    #[test]
    fn claude_step_with_output_properties_gets_a_json_schema() {
        let toml = "[[steps]]\nname = \"prd\"\noutput_properties = [\"prd_path\"]\n\n[steps.claude]\nprompt = \"Hi\"\n\n[[steps]]\nname = \"plain\"\nclaude.prompt = \"Hi\"\n";
        let workflow = Workflow::from_toml_str(toml).unwrap();

        let Request::Claude(with) = render_step(toml, "prd", &task("prd", None))
            .unwrap()
            .request
        else {
            panic!("expected a claude request");
        };
        let Request::Claude(without) = render_step(toml, "plain", &task("plain", None))
            .unwrap()
            .request
        else {
            panic!("expected a claude request");
        };

        let schema: Value = serde_json::from_str(with.json_schema.as_deref().unwrap()).unwrap();
        assert_eq!(
            schema,
            output::schema(workflow.step("prd").unwrap().output_properties())
        );
        assert_eq!(
            schema["properties"]["properties"]["required"],
            json!(["prd_path"])
        );
        assert_eq!(without.json_schema, None);
    }

    fn condition(when: &str, properties: Option<Value>) -> Condition {
        let toml =
            format!("[properties]\nbase = \"main\"\n\n[[steps]]\nname = \"a\"\nwhen = {when}\n");
        let workflow = Workflow::from_toml_str(&toml).unwrap();
        let step = workflow.step("a").unwrap();
        Templates::new().check(step, &task("a", properties), &workflow)
    }

    #[test]
    fn conditions_are_met_when_every_expression_is_true() {
        for when in [
            "[]",
            r#"["spec.exists == 'true'"]"#,
            r#"["git_worktree is defined", "spec.exists == 'true'"]"#,
            r#"["base == 'main'", "garage.task_id == 42"]"#,
        ] {
            let properties = json!({"spec": {"exists": "true"}, "git_worktree": "feature"});

            assert!(
                matches!(condition(when, Some(properties)), Condition::Met),
                "{when}"
            );
        }
    }

    #[test]
    fn first_false_expression_is_reported_and_stops_the_check() {
        let result = condition(
            r#"["git_worktree is defined", "missing == 'x'"]"#,
            Some(json!({})),
        );

        assert!(
            matches!(&result, Condition::Unmet(expression) if expression == "git_worktree is defined"),
            "{result:?}"
        );
    }

    #[test]
    fn missing_variables_fail_the_condition() {
        for when in [r#"["missing == 'x'"]"#, r#"["spec.exists == 'true'"]"#] {
            let result = condition(when, Some(json!({})));

            let Condition::Failed(expression, error) = result else {
                panic!("expected a failure for {when}, got {result:?}");
            };
            assert!(when.contains(&expression), "{when}");
            assert!(
                garage_common::format_error(error.as_ref()).contains("undefined"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn non_boolean_values_fail_the_condition() {
        let cases = [
            ("spec.exists", "expected a boolean, got string 'true'"),
            ("count", "expected a boolean, got number 1"),
            ("nothing", "expected a boolean, got none"),
        ];
        for (expression, message) in cases {
            let result = condition(
                &format!("[\"{expression}\"]"),
                Some(json!({"spec": {"exists": "true"}, "count": 1, "nothing": null})),
            );

            let Condition::Failed(failed, error) = result else {
                panic!("expected a failure for {expression}, got {result:?}");
            };
            assert_eq!(failed, expression);
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn outcome_names_the_result() {
        let render_error = anyhow::anyhow!("undefined value").context("failed to render prompt");
        let cases = [
            (
                Outcome::Exited(Process::Claude, ExitStatus::Code(0)),
                "success",
            ),
            (
                Outcome::Exited(Process::Cmd, ExitStatus::Code(0)),
                "success",
            ),
            (
                Outcome::Exited(Process::Cmd, ExitStatus::Code(3)),
                "exit code 3",
            ),
            (
                Outcome::Exited(Process::Claude, ExitStatus::Signal(2)),
                "signal 2",
            ),
            (
                Outcome::Exited(Process::Cmd, ExitStatus::Unknown),
                "unknown exit status",
            ),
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
