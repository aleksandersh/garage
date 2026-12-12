use std::fmt;
use std::sync::Arc;

use garage_common::TaskStatus;
use garage_workflow::{Step, Workflow};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    step: String,
    parent: Option<String>,
}

impl Unit {
    pub fn main(step: &str) -> Self {
        Self {
            step: step.to_owned(),
            parent: None,
        }
    }

    pub fn hook(step: &str, parent: &str) -> Self {
        Self {
            step: step.to_owned(),
            parent: Some(parent.to_owned()),
        }
    }

    pub fn step(&self) -> &str {
        &self.step
    }

    pub fn is_hook(&self) -> bool {
        self.parent.is_some()
    }

    pub fn rejection_status(&self) -> TaskStatus {
        if self.is_hook() {
            TaskStatus::Cancelled
        } else {
            TaskStatus::Draft
        }
    }
}

impl fmt::Display for Unit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.parent {
            None => write!(f, "step '{}'", self.step),
            Some(parent) => write!(f, "hook '{}' of step '{parent}'", self.step),
        }
    }
}

#[derive(Debug)]
pub enum Condition {
    Met,
    Unmet(String),
    Failed(String, anyhow::Error),
}

#[derive(Debug)]
pub enum Next {
    Start(Unit),
    Group(Unit),
    Skipped(Unit, String),
    ConditionFailed(Unit, String, anyhow::Error),
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Before(usize),
    When,
    Running,
    After(usize),
}

#[derive(Debug)]
struct Frame {
    unit: Unit,
    phase: Phase,
}

impl Frame {
    fn new(unit: Unit) -> Self {
        Self {
            unit,
            phase: Phase::Before(0),
        }
    }
}

#[derive(Debug)]
pub struct StepRun {
    workflow: Arc<Workflow>,
    task_id: i64,
    target: String,
    main: Unit,
    frames: Vec<Frame>,
    deferred: Vec<String>,
    begun: bool,
    main_started: bool,
}

impl StepRun {
    pub fn new(workflow: Arc<Workflow>, task_id: i64, target: &str, main: &str) -> Self {
        let main = Unit::main(main);
        Self {
            workflow,
            task_id,
            target: target.to_owned(),
            frames: vec![Frame::new(main.clone())],
            main,
            deferred: Vec::new(),
            begun: false,
            main_started: false,
        }
    }

    pub fn workflow(&self) -> &Arc<Workflow> {
        &self.workflow
    }

    pub fn task_id(&self) -> i64 {
        self.task_id
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn main(&self) -> &Unit {
        &self.main
    }

    pub fn main_started(&self) -> bool {
        self.main_started
    }

    pub fn mark_main_started(&mut self) {
        self.main_started = true;
    }

    pub fn begin(&mut self) -> Option<Vec<String>> {
        if self.begun {
            return None;
        }
        self.begun = true;
        Some(std::mem::take(&mut self.deferred))
    }

    pub fn defer(&mut self, line: String) -> Option<String> {
        if self.begun {
            Some(line)
        } else {
            self.deferred.push(line);
            None
        }
    }

    pub fn step(&self, unit: &Unit) -> &Step {
        self.workflow
            .step(unit.step())
            .expect("validated workflow has every referenced step")
    }

    pub fn advance(&mut self, mut check: impl FnMut(&Step) -> Condition) -> Next {
        let workflow = &self.workflow;
        let frames = &mut self.frames;
        loop {
            let Some(frame) = frames.last_mut() else {
                return Next::Finished;
            };
            let step = workflow
                .step(frame.unit.step())
                .expect("validated workflow has every referenced step");
            match frame.phase {
                Phase::Before(index) => match step.before().get(index) {
                    Some(hook) => {
                        frame.phase = Phase::Before(index + 1);
                        let hook = Unit::hook(hook, step.name());
                        frames.push(Frame::new(hook));
                    }
                    None => frame.phase = Phase::When,
                },
                Phase::When => match check(step) {
                    Condition::Met if step.executor().is_some() => {
                        frame.phase = Phase::Running;
                        return Next::Start(frame.unit.clone());
                    }
                    Condition::Met => {
                        frame.phase = Phase::After(0);
                        return Next::Group(frame.unit.clone());
                    }
                    Condition::Unmet(expression) => {
                        let unit = frames.pop().expect("current frame").unit;
                        return Next::Skipped(unit, expression);
                    }
                    Condition::Failed(expression, error) => {
                        return Next::ConditionFailed(frame.unit.clone(), expression, error);
                    }
                },
                Phase::Running => frame.phase = Phase::After(0),
                Phase::After(index) => match step.after().get(index) {
                    Some(hook) => {
                        frame.phase = Phase::After(index + 1);
                        let hook = Unit::hook(hook, step.name());
                        frames.push(Frame::new(hook));
                    }
                    None => {
                        frames.pop();
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use anyhow::anyhow;

    use super::*;

    const REVIEW: &str = r#"
[[steps]]
name = "review_spec"
before = ["prepare_environment", "checkout_branch", "detect_spec"]
when = ["spec.exists == 'true'"]
after = ["log_changes", "verify_review"]
claude.prompt = "/review-spec"

[[steps]]
name = "prepare_environment"
before = ["install"]
cmd.cmd = "./prepare.sh"

[[steps]]
name = "install"
cmd.cmd = "./install.sh"

[[steps]]
name = "checkout_branch"
when = ["skip_checkout is not defined"]
cmd.cmd = "git checkout"

[[steps]]
name = "detect_spec"
dependencies = ["install"]
cmd.cmd = "./detect.sh"

[[steps]]
name = "log_changes"
after = ["notify"]

[[steps]]
name = "notify"
cmd.cmd = "./notify.sh"

[[steps]]
name = "verify_review"
claude.prompt = "/verify"
"#;

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Start(String),
        Group(String),
        Skipped(String, String),
        Failed(String, String),
        Finished,
    }

    fn run(unmet: &[&str], failing: &[&str]) -> Vec<Event> {
        let workflow = Arc::new(Workflow::from_toml_str(REVIEW).unwrap());
        let mut run = StepRun::new(workflow, 1, "review_spec", "review_spec");
        let unmet: HashSet<&str> = unmet.iter().copied().collect();
        let failing: HashSet<&str> = failing.iter().copied().collect();
        let mut events = Vec::new();
        loop {
            let next = run.advance(|step| {
                if failing.contains(step.name()) {
                    Condition::Failed("broken".to_owned(), anyhow!("undefined value"))
                } else if unmet.contains(step.name()) {
                    Condition::Unmet("false".to_owned())
                } else {
                    Condition::Met
                }
            });
            match next {
                Next::Start(unit) => events.push(Event::Start(unit.to_string())),
                Next::Group(unit) => events.push(Event::Group(unit.to_string())),
                Next::Skipped(unit, expression) => {
                    let main = !unit.is_hook();
                    events.push(Event::Skipped(unit.to_string(), expression));
                    if main {
                        return events;
                    }
                }
                Next::ConditionFailed(unit, expression, _) => {
                    events.push(Event::Failed(unit.to_string(), expression));
                    return events;
                }
                Next::Finished => {
                    events.push(Event::Finished);
                    return events;
                }
            }
        }
    }

    fn start(unit: &str) -> Event {
        Event::Start(unit.to_owned())
    }

    #[test]
    fn runs_before_hooks_the_step_and_after_hooks_in_order() {
        assert_eq!(
            run(&[], &[]),
            [
                start("hook 'install' of step 'prepare_environment'"),
                start("hook 'prepare_environment' of step 'review_spec'"),
                start("hook 'checkout_branch' of step 'review_spec'"),
                start("hook 'detect_spec' of step 'review_spec'"),
                start("step 'review_spec'"),
                Event::Group("hook 'log_changes' of step 'review_spec'".to_owned()),
                start("hook 'notify' of step 'log_changes'"),
                start("hook 'verify_review' of step 'review_spec'"),
                Event::Finished,
            ]
        );
    }

    #[test]
    fn unmet_step_is_skipped_after_its_before_hooks() {
        assert_eq!(
            run(&["review_spec"], &[]),
            [
                start("hook 'install' of step 'prepare_environment'"),
                start("hook 'prepare_environment' of step 'review_spec'"),
                start("hook 'checkout_branch' of step 'review_spec'"),
                start("hook 'detect_spec' of step 'review_spec'"),
                Event::Skipped("step 'review_spec'".to_owned(), "false".to_owned()),
            ]
        );
    }

    #[test]
    fn unmet_hook_is_skipped_with_its_after_hooks_and_the_run_goes_on() {
        assert_eq!(
            run(&["checkout_branch", "log_changes"], &[]),
            [
                start("hook 'install' of step 'prepare_environment'"),
                start("hook 'prepare_environment' of step 'review_spec'"),
                Event::Skipped(
                    "hook 'checkout_branch' of step 'review_spec'".to_owned(),
                    "false".to_owned()
                ),
                start("hook 'detect_spec' of step 'review_spec'"),
                start("step 'review_spec'"),
                Event::Skipped(
                    "hook 'log_changes' of step 'review_spec'".to_owned(),
                    "false".to_owned()
                ),
                start("hook 'verify_review' of step 'review_spec'"),
                Event::Finished,
            ]
        );
    }

    #[test]
    fn failing_condition_stops_at_its_unit() {
        assert_eq!(
            run(&[], &["checkout_branch"]),
            [
                start("hook 'install' of step 'prepare_environment'"),
                start("hook 'prepare_environment' of step 'review_spec'"),
                Event::Failed(
                    "hook 'checkout_branch' of step 'review_spec'".to_owned(),
                    "broken".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn hook_dependencies_are_not_run() {
        let events = run(&[], &[]);

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Start(unit) if unit.starts_with("hook 'install'")))
                .count(),
            1
        );
    }

    #[test]
    fn repeated_hooks_run_each_time() {
        let workflow = Arc::new(
            Workflow::from_toml_str(
                "[[steps]]\nname = \"a\"\nbefore = [\"b\", \"b\"]\nafter = [\"b\"]\n\n[[steps]]\nname = \"b\"\ncmd.cmd = \"x\"\n",
            )
            .unwrap(),
        );
        let mut run = StepRun::new(workflow, 1, "a", "a");
        let mut units = Vec::new();
        loop {
            match run.advance(|_| Condition::Met) {
                Next::Start(unit) | Next::Group(unit) => units.push(unit.to_string()),
                Next::Finished => break,
                other => panic!("unexpected {other:?}"),
            }
        }

        assert_eq!(
            units,
            [
                "hook 'b' of step 'a'",
                "hook 'b' of step 'a'",
                "step 'a'",
                "hook 'b' of step 'a'",
            ]
        );
    }

    #[test]
    fn deferred_lines_are_returned_once_on_begin() {
        let workflow = Arc::new(Workflow::from_toml_str("[[steps]]\nname = \"a\"\n").unwrap());
        let mut run = StepRun::new(workflow, 1, "a", "a");

        assert_eq!(run.defer("one".to_owned()), None);
        assert_eq!(run.begin(), Some(vec!["one".to_owned()]));
        assert_eq!(run.begin(), None);
        assert_eq!(run.defer("two".to_owned()), Some("two".to_owned()));
    }

    #[test]
    fn units_name_their_parent() {
        assert_eq!(Unit::main("a").to_string(), "step 'a'");
        assert_eq!(Unit::hook("b", "a").to_string(), "hook 'b' of step 'a'");
        assert_eq!(Unit::main("a").rejection_status(), TaskStatus::Draft);
        assert_eq!(
            Unit::hook("b", "a").rejection_status(),
            TaskStatus::Cancelled
        );
    }
}
