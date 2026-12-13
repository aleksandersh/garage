use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use garage_common::{
    Agent, Effort, Model, ParseEffortError, ParseModelError, ParsePermissionModeError,
    ParseSandboxError, PermissionMode, Sandbox,
};

use crate::output::{self, OutputProperty, OutputPropertyProblem};
use minijinja::Environment;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::properties::{self, DefaultProperties, PropertyProblem};

#[derive(Debug, Clone, PartialEq)]
pub struct Workflow {
    steps: Vec<Step>,
    properties: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    name: String,
    executor: Option<StepExecutor>,
    dependencies: Vec<String>,
    queues: Vec<String>,
    before: Vec<String>,
    when: Vec<String>,
    after: Vec<String>,
    output_properties: Vec<OutputProperty>,
}

impl Step {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn executor(&self) -> Option<&StepExecutor> {
        self.executor.as_ref()
    }

    pub fn dependencies(&self) -> &[String] {
        &self.dependencies
    }

    pub fn queues(&self) -> &[String] {
        &self.queues
    }

    pub fn before(&self) -> &[String] {
        &self.before
    }

    pub fn when(&self) -> &[String] {
        &self.when
    }

    pub fn after(&self) -> &[String] {
        &self.after
    }

    pub fn output_properties(&self) -> &[OutputProperty] {
        &self.output_properties
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepExecutor {
    Claude(ClaudeStep),
    Codex(CodexStep),
    Cmd(CmdStep),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeStep {
    prompt: String,
    model: Model,
    effort: Effort,
    permission_mode: PermissionMode,
}

impl ClaudeStep {
    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    pub fn model(&self) -> &Model {
        &self.model
    }

    pub fn effort(&self) -> &Effort {
        &self.effort
    }

    pub fn permission_mode(&self) -> &PermissionMode {
        &self.permission_mode
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexStep {
    prompt: String,
    model: Option<Model>,
    effort: Option<Effort>,
    sandbox: Sandbox,
}

impl CodexStep {
    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    pub fn model(&self) -> Option<&Model> {
        self.model.as_ref()
    }

    pub fn effort(&self) -> Option<&Effort> {
        self.effort.as_ref()
    }

    pub fn sandbox(&self) -> &Sandbox {
        &self.sandbox
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdStep {
    cmd: String,
}

impl CmdStep {
    pub fn cmd(&self) -> &str {
        &self.cmd
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    #[error("cannot read workflow file '{}'", .path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot parse workflow file '{}'", .path.display())]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("workflow file '{}' is invalid:{}", .path.display(), lines(.violations))]
    Invalid {
        path: PathBuf,
        violations: Vec<Violation>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRef {
    pub position: usize,
    pub name: String,
}

impl fmt::Display for StepRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "step #{} '{}'", self.position, self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Violation {
    #[error("workflow has no steps")]
    NoSteps,
    #[error("{0}: name must contain a non-whitespace character")]
    BlankName(StepRef),
    #[error("{step}: duplicate name '{}', already used by step #{first}", .step.name)]
    DuplicateName { step: StepRef, first: usize },
    #[error(
        "{0}: step has more than one of [steps.claude], [steps.codex] and [steps.cmd]; a step has at most one executor"
    )]
    MultipleExecutors(StepRef),
    #[error(
        "{step}: name '{}' is reserved for the settings of the claude and codex executors", .step.name
    )]
    ReservedName { step: StepRef },
    #[error("{0}: prompt is required in [steps.codex]")]
    MissingPrompt(StepRef),
    #[error("{step}: prompt must be a string, got {value_type}")]
    PromptNotString {
        step: StepRef,
        value_type: &'static str,
    },
    #[error("{0}: prompt must contain a non-whitespace character")]
    BlankPrompt(StepRef),
    #[error("{step}: prompt has invalid template syntax: {message}")]
    InvalidTemplate { step: StepRef, message: String },
    #[error("{step}: {error}")]
    InvalidModel {
        step: StepRef,
        error: ParseModelError,
    },
    #[error("{step}: model must be a string, got {value_type}")]
    ModelNotString {
        step: StepRef,
        value_type: &'static str,
    },
    #[error("{step}: {error}")]
    InvalidEffort {
        step: StepRef,
        error: ParseEffortError,
    },
    #[error("{step}: effort must be a string, got {value_type}")]
    EffortNotString {
        step: StepRef,
        value_type: &'static str,
    },
    #[error("{step}: {error}")]
    InvalidSandbox {
        step: StepRef,
        error: ParseSandboxError,
    },
    #[error("{step}: sandbox must be a string, got {value_type}")]
    SandboxNotString {
        step: StepRef,
        value_type: &'static str,
    },
    #[error("{step}: {error}")]
    InvalidPermissionMode {
        step: StepRef,
        error: ParsePermissionModeError,
    },
    #[error("{step}: permission_mode must be a string, got {value_type}")]
    PermissionModeNotString {
        step: StepRef,
        value_type: &'static str,
    },
    #[error("{0}: cmd is required in [steps.cmd]")]
    MissingCmd(StepRef),
    #[error("{step}: cmd must be a string, got {value_type}")]
    CmdNotString {
        step: StepRef,
        value_type: &'static str,
    },
    #[error("{0}: cmd must contain a non-whitespace character")]
    BlankCmd(StepRef),
    #[error("{step}: cmd has invalid template syntax: {message}")]
    InvalidCmdTemplate { step: StepRef, message: String },
    #[error("{step}: dependency '{dependency}' does not match any step name")]
    UnknownDependency { step: StepRef, dependency: String },
    #[error("{step}: queues must be an array of strings, got {value_type}")]
    QueuesNotArray {
        step: StepRef,
        value_type: &'static str,
    },
    #[error("{step}: queue #{position} must be a string, got {value_type}")]
    QueueNotString {
        step: StepRef,
        position: usize,
        value_type: &'static str,
    },
    #[error("{step}: queue #{position} must contain a non-whitespace character")]
    BlankQueue { step: StepRef, position: usize },
    #[error("{step}: queue '{queue}' has invalid template syntax: {message}")]
    InvalidQueueTemplate {
        step: StepRef,
        queue: String,
        message: String,
    },
    #[error("dependencies form a cycle: {}", cycle_path(.0))]
    DependencyCycle(Vec<String>),
    #[error("{step}: {kind} must be an array of step names, got {value_type}")]
    HooksNotArray {
        step: StepRef,
        kind: HookKind,
        value_type: &'static str,
    },
    #[error("{step}: {kind} hook #{position} must be a string, got {value_type}")]
    HookNotString {
        step: StepRef,
        kind: HookKind,
        position: usize,
        value_type: &'static str,
    },
    #[error("{step}: {kind} hook '{hook}' does not match any step name")]
    UnknownHook {
        step: StepRef,
        kind: HookKind,
        hook: String,
    },
    #[error("hooks form a cycle: {}", cycle_path(.0))]
    HookCycle(Vec<String>),
    #[error("{step}: when must be an array of strings, got {value_type}")]
    ConditionsNotArray {
        step: StepRef,
        value_type: &'static str,
    },
    #[error("{step}: condition #{position} must be a string, got {value_type}")]
    ConditionNotString {
        step: StepRef,
        position: usize,
        value_type: &'static str,
    },
    #[error("{step}: condition #{position} must contain a non-whitespace character")]
    BlankCondition { step: StepRef, position: usize },
    #[error("{step}: condition '{condition}' has invalid expression syntax: {message}")]
    InvalidCondition {
        step: StepRef,
        condition: String,
        message: String,
    },
    #[error("{step}: output_properties must be an array, got {value_type}")]
    OutputPropertiesNotArray {
        step: StepRef,
        value_type: &'static str,
    },
    #[error("{step}: output property #{position}: {problem}")]
    InvalidOutputProperty {
        step: StepRef,
        position: usize,
        problem: OutputPropertyProblem,
    },
    #[error("properties.{key}: {problem}")]
    InvalidProperty {
        key: String,
        problem: PropertyProblem,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    Before,
    After,
}

impl fmt::Display for HookKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Before => "before",
            Self::After => "after",
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkflowFile {
    #[serde(default)]
    steps: Vec<StepEntry>,
    #[serde(default)]
    properties: toml::Table,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StepEntry {
    name: String,
    #[serde(default)]
    dependencies: Vec<String>,
    queues: Option<toml::Value>,
    before: Option<toml::Value>,
    when: Option<toml::Value>,
    after: Option<toml::Value>,
    output_properties: Option<toml::Value>,
    claude: Option<ClaudeEntry>,
    codex: Option<CodexEntry>,
    cmd: Option<CmdEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaudeEntry {
    prompt: String,
    model: Option<toml::Value>,
    effort: Option<toml::Value>,
    permission_mode: Option<toml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CodexEntry {
    prompt: Option<toml::Value>,
    model: Option<toml::Value>,
    effort: Option<toml::Value>,
    sandbox: Option<toml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CmdEntry {
    cmd: Option<toml::Value>,
}

impl Workflow {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, WorkflowError> {
        let path = path.as_ref();
        let source = fs::read_to_string(path).map_err(|source| WorkflowError::Read {
            path: path.to_owned(),
            source,
        })?;
        parse_and_validate(&source, path)
    }

    pub fn from_toml_str(source: &str) -> Result<Self, WorkflowError> {
        parse_and_validate(source, Path::new("<string>"))
    }

    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    pub fn properties(&self) -> &Map<String, Value> {
        &self.properties
    }

    pub fn step(&self, name: &str) -> Option<&Step> {
        self.steps.iter().find(|step| step.name == name)
    }

    pub fn dependencies<'a>(&'a self, target: &'a Step) -> Vec<&'a Step> {
        let mut visited = HashSet::from([target.name.as_str()]);
        let mut ordered = Vec::new();
        self.collect_dependencies(target, &mut visited, &mut ordered);
        ordered
    }

    fn collect_dependencies<'a>(
        &'a self,
        step: &Step,
        visited: &mut HashSet<&'a str>,
        ordered: &mut Vec<&'a Step>,
    ) {
        for name in &step.dependencies {
            if let Some(dependency) = self.step(name)
                && visited.insert(&dependency.name)
            {
                self.collect_dependencies(dependency, visited, ordered);
                ordered.push(dependency);
            }
        }
    }
}

fn parse_and_validate(source: &str, path: &Path) -> Result<Workflow, WorkflowError> {
    let file: WorkflowFile = toml::from_str(source).map_err(|source| WorkflowError::Parse {
        path: path.to_owned(),
        source,
    })?;
    validate(file).map_err(|violations| WorkflowError::Invalid {
        path: path.to_owned(),
        violations,
    })
}

fn validate(file: WorkflowFile) -> Result<Workflow, Vec<Violation>> {
    let WorkflowFile {
        steps: entries,
        properties,
    } = file;
    let first_by_name = first_index_by_name(&entries);
    let (defaults, mut violations) = match properties::validate(properties, &first_by_name) {
        Ok(defaults) => (defaults, Vec::new()),
        Err(violations) => (DefaultProperties::default(), violations),
    };
    if entries.is_empty() {
        violations.push(Violation::NoSteps);
        return Err(violations);
    }
    let mut steps = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let step = StepRef {
            position: index + 1,
            name: entry.name.clone(),
        };
        if is_blank(&entry.name) {
            violations.push(Violation::BlankName(step.clone()));
        } else if let Some(&first) = first_by_name.get(entry.name.as_str())
            && first != index
        {
            violations.push(Violation::DuplicateName {
                step: step.clone(),
                first: first + 1,
            });
        }
        if Agent::from_name(&entry.name).is_some() {
            violations.push(Violation::ReservedName { step: step.clone() });
        }
        let executor = match (&entry.claude, &entry.codex, &entry.cmd) {
            (None, None, None) => None,
            (Some(claude), None, None) => Some(StepExecutor::Claude(validate_claude(
                claude,
                &defaults,
                &step,
                &mut violations,
            ))),
            (None, Some(codex), None) => Some(StepExecutor::Codex(validate_codex(
                codex,
                &defaults,
                &step,
                &mut violations,
            ))),
            (None, None, Some(cmd)) => {
                Some(StepExecutor::Cmd(validate_cmd(cmd, &step, &mut violations)))
            }
            _ => {
                violations.push(Violation::MultipleExecutors(step.clone()));
                None
            }
        };
        for dependency in &entry.dependencies {
            if !first_by_name.contains_key(dependency.as_str()) {
                violations.push(Violation::UnknownDependency {
                    step: step.clone(),
                    dependency: dependency.clone(),
                });
            }
        }
        let queues = validate_queues(entry.queues.as_ref(), &step, &mut violations);
        let before = validate_hooks(
            entry.before.as_ref(),
            HookKind::Before,
            &first_by_name,
            &step,
            &mut violations,
        );
        let when = validate_conditions(entry.when.as_ref(), &step, &mut violations);
        let after = validate_hooks(
            entry.after.as_ref(),
            HookKind::After,
            &first_by_name,
            &step,
            &mut violations,
        );
        let output_properties =
            validate_output_properties(entry.output_properties.as_ref(), &step, &mut violations);
        steps.push(Step {
            name: entry.name.clone(),
            executor,
            dependencies: entry.dependencies.clone(),
            queues,
            before,
            when,
            after,
            output_properties,
        });
    }
    violations.extend(cycle_violations(&steps, &first_by_name));
    if violations.is_empty() {
        Ok(Workflow {
            steps,
            properties: defaults.variables,
        })
    } else {
        Err(violations)
    }
}

fn validate_claude(
    entry: &ClaudeEntry,
    defaults: &DefaultProperties,
    step: &StepRef,
    violations: &mut Vec<Violation>,
) -> ClaudeStep {
    validate_prompt(&entry.prompt, step, violations);
    let model = parse_text(entry.model.as_ref(), step, &MODEL, violations)
        .or_else(|| defaults.claude.model.clone())
        .unwrap_or_default();
    let effort = parse_text(entry.effort.as_ref(), step, &EFFORT, violations)
        .or_else(|| defaults.claude.effort.clone())
        .unwrap_or_default();
    let permission_mode = parse_text(
        entry.permission_mode.as_ref(),
        step,
        &PERMISSION_MODE,
        violations,
    )
    .unwrap_or_default();
    ClaudeStep {
        prompt: entry.prompt.clone(),
        model,
        effort,
        permission_mode,
    }
}

fn validate_codex(
    entry: &CodexEntry,
    defaults: &DefaultProperties,
    step: &StepRef,
    violations: &mut Vec<Violation>,
) -> CodexStep {
    let prompt = match &entry.prompt {
        None => {
            violations.push(Violation::MissingPrompt(step.clone()));
            String::new()
        }
        Some(toml::Value::String(prompt)) => {
            validate_prompt(prompt, step, violations);
            prompt.clone()
        }
        Some(other) => {
            violations.push(Violation::PromptNotString {
                step: step.clone(),
                value_type: other.type_str(),
            });
            String::new()
        }
    };
    let model = parse_text(entry.model.as_ref(), step, &MODEL, violations)
        .or_else(|| defaults.codex.model.clone());
    let effort = parse_text(entry.effort.as_ref(), step, &EFFORT, violations)
        .or_else(|| defaults.codex.effort.clone());
    let sandbox =
        parse_text(entry.sandbox.as_ref(), step, &SANDBOX, violations).unwrap_or_default();
    CodexStep {
        prompt,
        model,
        effort,
        sandbox,
    }
}

fn validate_prompt(prompt: &str, step: &StepRef, violations: &mut Vec<Violation>) {
    if is_blank(prompt) {
        violations.push(Violation::BlankPrompt(step.clone()));
    } else if let Err(err) = Environment::new().template_from_str(prompt) {
        violations.push(Violation::InvalidTemplate {
            step: step.clone(),
            message: template_error_message(&err, "prompt"),
        });
    }
}

struct TextSetting<T: FromStr> {
    invalid: fn(StepRef, T::Err) -> Violation,
    not_string: fn(StepRef, &'static str) -> Violation,
}

const MODEL: TextSetting<Model> = TextSetting {
    invalid: |step, error| Violation::InvalidModel { step, error },
    not_string: |step, value_type| Violation::ModelNotString { step, value_type },
};

const EFFORT: TextSetting<Effort> = TextSetting {
    invalid: |step, error| Violation::InvalidEffort { step, error },
    not_string: |step, value_type| Violation::EffortNotString { step, value_type },
};

const SANDBOX: TextSetting<Sandbox> = TextSetting {
    invalid: |step, error| Violation::InvalidSandbox { step, error },
    not_string: |step, value_type| Violation::SandboxNotString { step, value_type },
};

const PERMISSION_MODE: TextSetting<PermissionMode> = TextSetting {
    invalid: |step, error| Violation::InvalidPermissionMode { step, error },
    not_string: |step, value_type| Violation::PermissionModeNotString { step, value_type },
};

fn parse_text<T: FromStr>(
    value: Option<&toml::Value>,
    step: &StepRef,
    setting: &TextSetting<T>,
    violations: &mut Vec<Violation>,
) -> Option<T> {
    let parsed = match value? {
        toml::Value::String(text) => text
            .parse()
            .map_err(|error| (setting.invalid)(step.clone(), error)),
        other => Err((setting.not_string)(step.clone(), other.type_str())),
    };
    parsed.map_err(|violation| violations.push(violation)).ok()
}

fn validate_cmd(entry: &CmdEntry, step: &StepRef, violations: &mut Vec<Violation>) -> CmdStep {
    let cmd = match &entry.cmd {
        None => {
            violations.push(Violation::MissingCmd(step.clone()));
            String::new()
        }
        Some(toml::Value::String(cmd)) => {
            if is_blank(cmd) {
                violations.push(Violation::BlankCmd(step.clone()));
            } else if let Err(err) = Environment::new().template_from_str(cmd) {
                violations.push(Violation::InvalidCmdTemplate {
                    step: step.clone(),
                    message: template_error_message(&err, "cmd"),
                });
            }
            cmd.clone()
        }
        Some(other) => {
            violations.push(Violation::CmdNotString {
                step: step.clone(),
                value_type: other.type_str(),
            });
            String::new()
        }
    };
    CmdStep { cmd }
}

fn validate_queues(
    value: Option<&toml::Value>,
    step: &StepRef,
    violations: &mut Vec<Violation>,
) -> Vec<String> {
    let entries = match value {
        None => return Vec::new(),
        Some(toml::Value::Array(entries)) => entries,
        Some(other) => {
            violations.push(Violation::QueuesNotArray {
                step: step.clone(),
                value_type: other.type_str(),
            });
            return Vec::new();
        }
    };
    let mut queues = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let position = index + 1;
        let toml::Value::String(queue) = entry else {
            violations.push(Violation::QueueNotString {
                step: step.clone(),
                position,
                value_type: entry.type_str(),
            });
            continue;
        };
        if is_blank(queue) {
            violations.push(Violation::BlankQueue {
                step: step.clone(),
                position,
            });
        } else if let Err(err) = Environment::new().template_from_str(queue) {
            violations.push(Violation::InvalidQueueTemplate {
                step: step.clone(),
                queue: queue.clone(),
                message: template_error_message(&err, "queue"),
            });
        }
        queues.push(queue.clone());
    }
    queues
}

fn cycle_violations(steps: &[Step], first_by_name: &HashMap<&str, usize>) -> Vec<Violation> {
    let names: Vec<&str> = steps.iter().map(|step| step.name.as_str()).collect();
    let dependencies: Vec<Vec<&str>> = steps
        .iter()
        .map(|step| step.dependencies.iter().map(String::as_str).collect())
        .collect();
    let hooks: Vec<Vec<&str>> = steps
        .iter()
        .map(|step| {
            step.before
                .iter()
                .chain(&step.after)
                .map(String::as_str)
                .collect()
        })
        .collect();
    let dependency_cycles = find_cycles(&names, &dependencies, first_by_name)
        .into_iter()
        .map(Violation::DependencyCycle);
    let hook_cycles = find_cycles(&names, &hooks, first_by_name)
        .into_iter()
        .map(Violation::HookCycle);
    dependency_cycles.chain(hook_cycles).collect()
}

fn validate_hooks(
    value: Option<&toml::Value>,
    kind: HookKind,
    first_by_name: &HashMap<&str, usize>,
    step: &StepRef,
    violations: &mut Vec<Violation>,
) -> Vec<String> {
    let entries = match value {
        None => return Vec::new(),
        Some(toml::Value::Array(entries)) => entries,
        Some(other) => {
            violations.push(Violation::HooksNotArray {
                step: step.clone(),
                kind,
                value_type: other.type_str(),
            });
            return Vec::new();
        }
    };
    let mut hooks = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let toml::Value::String(hook) = entry else {
            violations.push(Violation::HookNotString {
                step: step.clone(),
                kind,
                position: index + 1,
                value_type: entry.type_str(),
            });
            continue;
        };
        if !first_by_name.contains_key(hook.as_str()) {
            violations.push(Violation::UnknownHook {
                step: step.clone(),
                kind,
                hook: hook.clone(),
            });
        }
        hooks.push(hook.clone());
    }
    hooks
}

fn validate_conditions(
    value: Option<&toml::Value>,
    step: &StepRef,
    violations: &mut Vec<Violation>,
) -> Vec<String> {
    let entries = match value {
        None => return Vec::new(),
        Some(toml::Value::Array(entries)) => entries,
        Some(other) => {
            violations.push(Violation::ConditionsNotArray {
                step: step.clone(),
                value_type: other.type_str(),
            });
            return Vec::new();
        }
    };
    let mut conditions = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let position = index + 1;
        let toml::Value::String(condition) = entry else {
            violations.push(Violation::ConditionNotString {
                step: step.clone(),
                position,
                value_type: entry.type_str(),
            });
            continue;
        };
        if is_blank(condition) {
            violations.push(Violation::BlankCondition {
                step: step.clone(),
                position,
            });
        } else if let Err(err) = Environment::new().compile_expression(condition) {
            violations.push(Violation::InvalidCondition {
                step: step.clone(),
                condition: condition.clone(),
                message: template_error_message(&err, "condition"),
            });
        }
        conditions.push(condition.clone());
    }
    conditions
}

fn validate_output_properties(
    value: Option<&toml::Value>,
    step: &StepRef,
    violations: &mut Vec<Violation>,
) -> Vec<OutputProperty> {
    let entries = match value {
        None => return Vec::new(),
        Some(toml::Value::Array(entries)) => entries,
        Some(other) => {
            violations.push(Violation::OutputPropertiesNotArray {
                step: step.clone(),
                value_type: other.type_str(),
            });
            return Vec::new();
        }
    };
    let (properties, problems) = output::parse(entries);
    violations.extend(problems.into_iter().map(|(position, problem)| {
        Violation::InvalidOutputProperty {
            step: step.clone(),
            position,
            problem,
        }
    }));
    properties
}

fn first_index_by_name(entries: &[StepEntry]) -> HashMap<&str, usize> {
    let mut first_by_name = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if !is_blank(&entry.name) {
            first_by_name.entry(entry.name.as_str()).or_insert(index);
        }
    }
    first_by_name
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Color {
    White,
    Gray,
    Black,
}

fn find_cycles(
    names: &[&str],
    edges: &[Vec<&str>],
    first_by_name: &HashMap<&str, usize>,
) -> Vec<Vec<String>> {
    let mut search = CycleSearch {
        names,
        edges,
        first_by_name,
        color: vec![Color::White; names.len()],
        path: Vec::new(),
        cycles: Vec::new(),
    };
    for start in 0..names.len() {
        if search.color[start] == Color::White {
            search.visit(start);
        }
    }
    search.cycles
}

struct CycleSearch<'a> {
    names: &'a [&'a str],
    edges: &'a [Vec<&'a str>],
    first_by_name: &'a HashMap<&'a str, usize>,
    color: Vec<Color>,
    path: Vec<usize>,
    cycles: Vec<Vec<String>>,
}

impl CycleSearch<'_> {
    fn visit(&mut self, node: usize) {
        self.color[node] = Color::Gray;
        self.path.push(node);
        for name in &self.edges[node] {
            let Some(&next) = self.first_by_name.get(name) else {
                continue;
            };
            match self.color[next] {
                Color::White => self.visit(next),
                Color::Gray => {
                    if let Some(cycle_start) = self.path.iter().position(|&i| i == next) {
                        let cycle = self.path[cycle_start..]
                            .iter()
                            .map(|&i| self.names[i].to_owned())
                            .collect();
                        self.cycles.push(cycle);
                    }
                }
                Color::Black => {}
            }
        }
        self.path.pop();
        self.color[node] = Color::Black;
    }
}

fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

fn template_error_message(err: &minijinja::Error, source: &str) -> String {
    let detail = err
        .detail()
        .map_or_else(|| err.kind().to_string(), str::to_owned);
    match err.line() {
        Some(line) => format!("{detail} ({source} line {line})"),
        None => detail,
    }
}

fn lines(violations: &[Violation]) -> String {
    use std::fmt::Write;
    violations
        .iter()
        .fold(String::new(), |mut output, violation| {
            let _ = write!(output, "\n  {violation}");
            output
        })
}

fn cycle_path(names: &[String]) -> String {
    names
        .iter()
        .chain(names.first())
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(" -> ")
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use garage_common::ParsePropertyKeyError;

    use crate::output::{OutputType, ParseOutputTypeError};
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    const EXAMPLE: &str = r#"
[[steps]]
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

    const PIPELINE: &str = r#"
[[steps]]
name = "create_worktree"

[steps.claude]
prompt = "create git worktree {{ feature_name }}"

[[steps]]
name = "checkout_branch"

[steps.claude]
prompt = "checkout git branch {{ feature_name }}"

[[steps]]
name = "write_prd"
dependencies = ["create_worktree", "checkout_branch"]

[steps.claude]
prompt = "/prd {{ prd_file }}"

[[steps]]
name = "setup_environment"

[steps.claude]
prompt = "run init.sh script to set up environment."

[[steps]]
name = "write_code"
dependencies = ["write_prd", "setup_environment"]

[steps.claude]
prompt = "Implement {{ prd_file }} PRD."
"#;

    fn load(source: &str) -> Result<Workflow, WorkflowError> {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("workflow.toml");
        fs::write(&path, source).unwrap();
        Workflow::load(&path)
    }

    fn parse(source: &str) -> Workflow {
        load(source).unwrap_or_else(|err| panic!("{err}"))
    }

    fn violations(source: &str) -> Vec<Violation> {
        match load(source) {
            Err(WorkflowError::Invalid { violations, .. }) => violations,
            result => panic!("expected violations, got {result:?}"),
        }
    }

    fn parse_error(source: &str) -> String {
        match load(source) {
            Err(WorkflowError::Parse { source, .. }) => source.to_string(),
            result => panic!("expected a parse error, got {result:?}"),
        }
    }

    fn step(name: &str, prompt: &str) -> String {
        format!("[[steps]]\nname = \"{name}\"\nclaude.prompt = \"{prompt}\"\n\n")
    }

    fn with_dependencies(name: &str, dependencies: &[&str]) -> String {
        let dependencies = dependencies
            .iter()
            .map(|dependency| format!("\"{dependency}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "[[steps]]\nname = \"{name}\"\nclaude.prompt = \"Hi\"\ndependencies = [{dependencies}]\n\n"
        )
    }

    fn dependency_names(workflow: &Workflow, target: &str) -> Vec<String> {
        let target = workflow.step(target).unwrap();
        workflow
            .dependencies(target)
            .into_iter()
            .map(|step| step.name().to_owned())
            .collect()
    }

    fn model(name: &str) -> Model {
        name.parse().unwrap()
    }

    fn with_model(model: &str) -> String {
        format!("[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.model = \"{model}\"\n")
    }

    fn claude(step: &Step) -> &ClaudeStep {
        match step.executor() {
            Some(StepExecutor::Claude(claude)) => claude,
            executor => panic!("step '{}' has executor {executor:?}", step.name()),
        }
    }

    fn codex(step: &Step) -> &CodexStep {
        match step.executor() {
            Some(StepExecutor::Codex(codex)) => codex,
            executor => panic!("step '{}' has executor {executor:?}", step.name()),
        }
    }

    fn at(position: usize, name: &str) -> StepRef {
        StepRef {
            position,
            name: name.to_owned(),
        }
    }

    #[test]
    fn parses_example_with_defaults() {
        let workflow = parse(EXAMPLE);

        assert_eq!(workflow.steps().len(), 2);
        let greeting = &workflow.steps()[0];
        assert_eq!(greeting.name(), "greeting");
        assert_eq!(
            claude(greeting).prompt(),
            "My name is {{ user_name }}. What is yours?"
        );
        assert_eq!(claude(greeting).model(), &model("claude-opus-4-6"));
        assert_eq!(claude(greeting).effort().as_str(), "xhigh");
        assert_eq!(greeting.dependencies(), [] as [String; 0]);

        let farewell = &workflow.steps()[1];
        assert_eq!(farewell.name(), "farewell");
        assert_eq!(claude(farewell).prompt(), "OK, bye!");
        assert_eq!(claude(farewell).model(), &model("claude-opus-5-5"));
        assert_eq!(claude(farewell).effort().as_str(), "xhigh");
    }

    #[test]
    fn parses_dependencies_in_declared_order() {
        let workflow = parse(PIPELINE);

        let dependencies: Vec<(&str, &[String])> = workflow
            .steps()
            .iter()
            .map(|step| (step.name(), step.dependencies()))
            .collect();
        assert_eq!(
            dependencies,
            [
                ("create_worktree", &[][..]),
                ("checkout_branch", &[]),
                (
                    "write_prd",
                    &["create_worktree".to_owned(), "checkout_branch".to_owned()]
                ),
                ("setup_environment", &[]),
                (
                    "write_code",
                    &["write_prd".to_owned(), "setup_environment".to_owned()]
                ),
            ]
        );
    }

    #[test]
    fn accepts_dependencies_on_steps_defined_later_and_empty_dependencies() {
        let workflow =
            parse(&[with_dependencies("a", &["b"]), with_dependencies("b", &[])].concat());

        assert_eq!(workflow.steps()[0].dependencies(), ["b"]);
        assert_eq!(workflow.steps()[1].dependencies(), [] as [String; 0]);
    }

    #[test]
    fn finds_steps_by_exact_name() {
        let workflow = parse(EXAMPLE);

        assert_eq!(workflow.step("farewell"), Some(&workflow.steps()[1]));
        for missing in ["Farewell", "farewell ", ""] {
            assert_eq!(workflow.step(missing), None, "{missing:?}");
        }
    }

    #[test]
    fn orders_dependencies_depth_first_before_their_dependents() {
        let workflow = parse(PIPELINE);

        assert_eq!(
            dependency_names(&workflow, "write_code"),
            [
                "create_worktree",
                "checkout_branch",
                "write_prd",
                "setup_environment"
            ]
        );
        assert_eq!(
            dependency_names(&workflow, "write_prd"),
            ["create_worktree", "checkout_branch"]
        );
        assert_eq!(
            dependency_names(&workflow, "create_worktree"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn lists_shared_dependencies_once() {
        let workflow = parse(
            &[
                with_dependencies("base", &[]),
                with_dependencies("left", &["base"]),
                with_dependencies("right", &["base", "left"]),
                with_dependencies("top", &["left", "right", "base"]),
            ]
            .concat(),
        );

        assert_eq!(
            dependency_names(&workflow, "top"),
            ["base", "left", "right"]
        );
    }

    #[test]
    fn rejects_dependency_cycles() {
        let vs = violations(
            &[
                with_dependencies("a", &["b"]),
                with_dependencies("b", &["a", "c"]),
                with_dependencies("c", &["c"]),
            ]
            .concat(),
        );

        assert!(
            vs.iter()
                .any(|v| matches!(v, Violation::DependencyCycle(_))),
            "{vs:?}"
        );
    }

    #[test]
    fn rejects_self_dependency() {
        let vs = violations(&with_dependencies("x", &["x"]));

        assert_eq!(vs, [Violation::DependencyCycle(vec!["x".to_owned()])]);
        assert_eq!(vs[0].to_string(), "dependencies form a cycle: 'x' -> 'x'");
    }

    #[test]
    fn returns_given_model_and_effort() {
        let workflow = parse(
            "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.model = \"claude-sonnet-5-5\"\nclaude.effort = \"low\"\n",
        );

        assert_eq!(
            claude(&workflow.steps()[0]).model(),
            &model("claude-sonnet-5-5")
        );
        assert_eq!(claude(&workflow.steps()[0]).effort().as_str(), "low");
    }

    #[test]
    fn accepts_any_non_blank_effort_unchanged() {
        for effort in [
            "low", "medium", "high", "xhigh", "max", "turbo", "Max", " high ",
        ] {
            let workflow = parse(&format!(
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.effort = \"{effort}\"\n"
            ));

            assert_eq!(claude(&workflow.steps()[0]).effort().as_str(), effort);
        }
    }

    #[test]
    fn accepts_any_non_blank_model_unchanged() {
        for name in [
            "claude-opus-6-0",
            "opus",
            "CLAUDE-OPUS-4-6",
            "my-custom-model",
            " claude-opus-5-5 ",
        ] {
            let workflow = parse(&with_model(name));

            assert_eq!(claude(&workflow.steps()[0]).model().as_str(), name);
        }
    }

    #[test]
    fn keeps_multi_line_prompt_byte_for_byte() {
        let workflow = parse(
            "[[steps]]\nname = \"a\"\nclaude.prompt = \"\"\"\n  First line\n\tSecond {{ x }}\n\n  \"\"\"\n",
        );

        assert_eq!(
            claude(&workflow.steps()[0]).prompt(),
            "  First line\n\tSecond {{ x }}\n\n  "
        );
    }

    #[test]
    fn does_not_render_templates() {
        let workflow = parse(&step("a", "Hi {{ anything }}"));

        assert_eq!(claude(&workflow.steps()[0]).prompt(), "Hi {{ anything }}");
    }

    #[test]
    fn step_names_are_case_sensitive() {
        let workflow = parse(&[step("Greeting", "Hi"), step("greeting", "Hi")].concat());

        assert_eq!(workflow.steps().len(), 2);
    }

    #[test]
    fn rejects_duplicate_names() {
        let violations = violations(&[step("greeting", "Hi"), step("greeting", "Hi")].concat());

        assert_eq!(
            violations,
            [Violation::DuplicateName {
                step: at(2, "greeting"),
                first: 1,
            }]
        );
        assert_eq!(
            violations[0].to_string(),
            "step #2 'greeting': duplicate name 'greeting', already used by step #1"
        );
    }

    #[test]
    fn rejects_blank_names() {
        for name in ["", "   "] {
            let violations = violations(&step(name, "Hi"));

            assert_eq!(violations, [Violation::BlankName(at(1, name))]);
            assert!(violations[0].to_string().contains("name"), "{name:?}");
        }
    }

    #[test]
    fn rejects_blank_models() {
        for name in ["", "   ", "\\t"] {
            let violations = violations(&with_model(name));

            assert_eq!(
                violations,
                [Violation::InvalidModel {
                    step: at(1, "a"),
                    error: ParseModelError::Blank,
                }],
                "{name:?}"
            );
            assert_eq!(
                violations[0].to_string(),
                "step #1 'a': model must contain a non-whitespace character"
            );
        }
    }

    #[test]
    fn rejects_non_string_models() {
        for (value, value_type) in [
            ("4", "integer"),
            ("true", "boolean"),
            ("[\"opus\"]", "array"),
        ] {
            let violations = violations(&format!(
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.model = {value}\n"
            ));

            assert_eq!(
                violations,
                [Violation::ModelNotString {
                    step: at(1, "a"),
                    value_type,
                }],
                "{value}"
            );
            assert_eq!(
                violations[0].to_string(),
                format!("step #1 'a': model must be a string, got {value_type}")
            );
        }
    }

    fn with_permission_mode(value: &str) -> String {
        format!(
            "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.permission_mode = {value}\n"
        )
    }

    #[test]
    fn claude_steps_default_to_auto_permission_mode() {
        let workflow = parse(&step("a", "Hi"));

        assert_eq!(
            claude(&workflow.steps()[0]).permission_mode().as_str(),
            "auto"
        );
    }

    #[test]
    fn accepts_any_non_blank_permission_mode_unchanged() {
        for mode in [
            "acceptEdits",
            "plan",
            "bypassPermissions",
            "someFutureMode",
            "PLAN",
            " plan ",
        ] {
            let workflow = parse(&with_permission_mode(&format!("\"{mode}\"")));

            assert_eq!(
                claude(&workflow.steps()[0]).permission_mode().as_str(),
                mode
            );
        }
    }

    #[test]
    fn permission_mode_applies_only_to_its_own_step() {
        let workflow = parse(&format!(
            "{}\n{}",
            with_permission_mode("\"plan\""),
            step("b", "Hi")
        ));

        assert_eq!(
            claude(&workflow.steps()[0]).permission_mode().as_str(),
            "plan"
        );
        assert_eq!(
            claude(&workflow.steps()[1]).permission_mode().as_str(),
            "auto"
        );
    }

    #[test]
    fn rejects_blank_permission_modes() {
        for value in ["\"\"", "\"   \"", "\"\\t\""] {
            let violations = violations(&with_permission_mode(value));

            assert_eq!(
                violations,
                [Violation::InvalidPermissionMode {
                    step: at(1, "a"),
                    error: ParsePermissionModeError::Blank,
                }],
                "{value}"
            );
            assert_eq!(
                violations[0].to_string(),
                "step #1 'a': permission_mode must contain a non-whitespace character"
            );
        }
    }

    #[test]
    fn rejects_non_string_permission_modes() {
        for (value, value_type) in [
            ("1", "integer"),
            ("true", "boolean"),
            ("[\"plan\"]", "array"),
            ("{ mode = \"plan\" }", "table"),
        ] {
            let violations = violations(&with_permission_mode(value));

            assert_eq!(
                violations,
                [Violation::PermissionModeNotString {
                    step: at(1, "a"),
                    value_type,
                }],
                "{value}"
            );
            assert_eq!(
                violations[0].to_string(),
                format!("step #1 'a': permission_mode must be a string, got {value_type}")
            );
        }
    }

    #[test]
    fn rejects_permission_mode_outside_claude_block() {
        for source in [
            "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\npermission_mode = \"plan\"\n",
            "[[steps]]\nname = \"a\"\ncmd.cmd = \"echo\"\ncmd.permission_mode = \"plan\"\n",
            "[[steps]]\nname = \"a\"\npermission_mode = \"plan\"\n",
        ] {
            let message = parse_error(source);

            assert!(
                message.contains("unknown field `permission_mode`"),
                "{source:?}: {message}"
            );
        }
    }

    #[test]
    fn reports_invalid_permission_mode_with_other_violations() {
        let source = [
            "[[steps]]\nname = \"work\"\nclaude.prompt = \"Do it\"\nclaude.permission_mode = \" \"\ndependencies = [\"nowhere\"]\n\n".to_owned(),
            "[[steps]]\nname = \"plan\"\nclaude.prompt = \"Plan\"\nclaude.permission_mode = 1\nclaude.effort = \" \"\n\n".to_owned(),
        ]
        .concat();

        assert_eq!(
            violations(&source),
            [
                Violation::InvalidPermissionMode {
                    step: at(1, "work"),
                    error: ParsePermissionModeError::Blank,
                },
                Violation::UnknownDependency {
                    step: at(1, "work"),
                    dependency: "nowhere".to_owned(),
                },
                Violation::InvalidEffort {
                    step: at(2, "plan"),
                    error: ParseEffortError::Blank,
                },
                Violation::PermissionModeNotString {
                    step: at(2, "plan"),
                    value_type: "integer",
                },
            ]
        );
    }

    #[test]
    fn rejects_blank_efforts() {
        for effort in ["", " ", "\\t"] {
            let violations = violations(&format!(
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.effort = \"{effort}\"\n"
            ));

            assert_eq!(
                violations,
                [Violation::InvalidEffort {
                    step: at(1, "a"),
                    error: ParseEffortError::Blank,
                }],
                "{effort:?}"
            );
            assert_eq!(
                violations[0].to_string(),
                "step #1 'a': effort must contain a non-whitespace character"
            );
        }
    }

    #[test]
    fn rejects_non_string_efforts() {
        for (value, value_type) in [
            ("true", "boolean"),
            ("2", "integer"),
            ("[\"low\"]", "array"),
        ] {
            let violations = violations(&format!(
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.effort = {value}\n"
            ));

            assert_eq!(
                violations,
                [Violation::EffortNotString {
                    step: at(1, "a"),
                    value_type,
                }],
                "{value}"
            );
            assert_eq!(
                violations[0].to_string(),
                format!("step #1 'a': effort must be a string, got {value_type}")
            );
        }
    }

    #[test]
    fn rejects_blank_prompts() {
        for prompt in ["", "  \\n\\t "] {
            let violations = violations(&step("a", prompt));

            assert_eq!(violations, [Violation::BlankPrompt(at(1, "a"))]);
            assert!(violations[0].to_string().contains("step #1 'a'"));
        }
    }

    #[test]
    fn rejects_invalid_template_syntax() {
        let violations = violations(&step("a", "Hello {{ user_name"));

        assert_eq!(violations.len(), 1);
        assert!(
            matches!(&violations[0], Violation::InvalidTemplate { step, .. } if *step == at(1, "a")),
            "{violations:?}"
        );
        let message = violations[0].to_string();
        assert!(
            message.starts_with("step #1 'a': prompt has invalid template syntax: "),
            "{message}"
        );
    }

    #[test]
    fn rejects_on_complete_as_unknown_field() {
        let message =
            parse_error("[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\non_complete = \"b\"\n");

        assert!(message.contains("on_complete"), "{message}");
    }

    #[test]
    fn rejects_unknown_dependencies() {
        let violations = violations(
            &[
                with_dependencies("a", &["undefined_step", "b", ""]),
                with_dependencies("b", &["A"]),
            ]
            .concat(),
        );

        assert_eq!(
            violations,
            [
                Violation::UnknownDependency {
                    step: at(1, "a"),
                    dependency: "undefined_step".to_owned(),
                },
                Violation::UnknownDependency {
                    step: at(1, "a"),
                    dependency: String::new(),
                },
                Violation::UnknownDependency {
                    step: at(2, "b"),
                    dependency: "A".to_owned(),
                },
            ]
        );
        assert_eq!(
            violations[0].to_string(),
            "step #1 'a': dependency 'undefined_step' does not match any step name"
        );
    }

    #[test]
    fn rejects_workflows_without_steps() {
        for source in ["", "# nothing here\n", "steps = []\n"] {
            let violations = violations(source);

            assert_eq!(violations, [Violation::NoSteps], "{source:?}");
            assert_eq!(violations[0].to_string(), "workflow has no steps");
        }
    }

    #[test]
    fn rejects_structure_errors() {
        let cases = [
            (
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\non_compete = \"b\"\n",
                "on_compete",
            ),
            (
                "version = 1\n[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\n",
                "version",
            ),
            (
                "[[steps]]\nname = \"a\"\nclaude.prompt = 5\n",
                "invalid type",
            ),
            ("[[steps]]\nclaude.prompt = \"Hi\"\n", "name"),
            ("[[steps]]\nname = \"a\"\nclaude.model = \"x\"\n", "prompt"),
            ("[[steps]]\nname = \"a\"\nclaude = \"Hi\"\n", "invalid type"),
            ("[[steps]]\nname = \"a\"\ncmd = \"echo\"\n", "invalid type"),
            (
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.queues = []\n",
                "queues",
            ),
            (
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.cmd = \"echo\"\n",
                "cmd",
            ),
            (
                "[[steps]]\nname = \"a\"\ncmd.cmd = \"echo\"\ncmd.prompt = \"Hi\"\n",
                "prompt",
            ),
            (
                "[[steps]]\nname = \"a\"\ncmd.cmd = \"echo\"\ncmd.dir = \"/tmp\"\n",
                "dir",
            ),
            (
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.sandbox = \"read-only\"\n",
                "sandbox",
            ),
            (
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nsandbox = \"read-only\"\n",
                "sandbox",
            ),
            (
                "[[steps]]\nname = \"a\"\ncmd.cmd = \"echo\"\ncmd.sandbox = \"read-only\"\n",
                "sandbox",
            ),
            (
                "[[steps]]\nname = \"a\"\ncodex.prompt = \"Hi\"\ncodex.permission_mode = \"plan\"\n",
                "permission_mode",
            ),
            (
                "[[steps]]\nname = \"a\"\ncodex.prompt = \"Hi\"\ncodex.cmd = \"echo\"\n",
                "cmd",
            ),
            ("[[steps]]\nname = \"a\"\ncodex = \"Hi\"\n", "invalid type"),
            (
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\non_complete = [\"b\"]\n",
                "on_complete",
            ),
            (
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\ndependencies = \"a\"\n",
                "invalid type",
            ),
            (
                "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\ndependencies = [1]\n",
                "invalid type",
            ),
        ];

        for (source, expected) in cases {
            let message = parse_error(source);

            assert!(message.contains(expected), "{source:?}: {message}");
        }
    }

    #[test]
    fn reports_missing_required_fields_by_name() {
        assert!(
            parse_error("[[steps]]\nclaude.prompt = \"Hi\"\n").contains("missing field `name`")
        );
        assert!(
            parse_error("[[steps]]\nname = \"a\"\n\n[steps.claude]\neffort = \"low\"\n")
                .contains("missing field `prompt`")
        );
    }

    #[test]
    fn reports_line_of_invalid_toml() {
        let message = parse_error("[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\n");

        assert!(message.contains("line 3"), "{message}");
    }

    #[test]
    fn reports_all_violations_together() {
        let source = [
            step("greeting", "Hi"),
            step("greeting", "Hi again"),
            "[[steps]]\nname = \"work\"\nclaude.prompt = \"Do it\"\nclaude.effort = \"\"\ndependencies = [\"nowhere\"]\n\n".to_owned(),
        ]
        .concat();

        assert_eq!(
            violations(&source),
            [
                Violation::DuplicateName {
                    step: at(2, "greeting"),
                    first: 1,
                },
                Violation::InvalidEffort {
                    step: at(3, "work"),
                    error: ParseEffortError::Blank,
                },
                Violation::UnknownDependency {
                    step: at(3, "work"),
                    dependency: "nowhere".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn invalid_error_lists_one_violation_per_line() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bad.toml");
        fs::write(&path, [step("a", "Hi"), step("a", "Hi")].concat()).unwrap();

        let message = Workflow::load(&path).unwrap_err().to_string();

        assert_eq!(
            message,
            format!(
                "workflow file '{}' is invalid:\n  step #2 'a': duplicate name 'a', already used by step #1",
                path.display()
            )
        );
    }

    const DEFAULTS: &str = r#"
[properties]
claude.model = "claude-opus-4-6"
claude.effort = "low"
git_base_branch = "origin/main"

[[steps]]
name = "prd"

[steps.claude]
prompt = "Write the PRD from {{ git_base_branch }}"

[[steps]]
name = "code"

[steps.claude]
prompt = "Implement"
model = "claude-sonnet-5-5"
effort = "high"
"#;

    fn with_properties(properties: &str) -> String {
        format!("[properties]\n{properties}\n\n{}", step("prd", "Hi"))
    }

    fn property_violations(properties: &str) -> Vec<Violation> {
        violations(&with_properties(properties))
    }

    fn invalid(key: &str, problem: PropertyProblem) -> Violation {
        Violation::InvalidProperty {
            key: key.to_owned(),
            problem,
        }
    }

    fn json_object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            other => panic!("expected an object, got {other}"),
        }
    }

    #[test]
    fn workflow_without_properties_has_no_defaults() {
        let workflow = parse(EXAMPLE);

        assert!(workflow.properties().is_empty());
        assert_eq!(
            claude(&workflow.steps()[1]).model(),
            &model("claude-opus-5-5")
        );
        assert_eq!(claude(&workflow.steps()[1]).effort().as_str(), "xhigh");
    }

    #[test]
    fn loads_the_proposal_example() {
        let workflow = parse(DEFAULTS);

        assert_eq!(
            workflow.properties(),
            &json_object(json!({"git_base_branch": "origin/main"}))
        );
    }

    #[test]
    fn steps_without_model_and_effort_use_the_defaults_from_properties() {
        let workflow = parse(DEFAULTS);

        let prd = workflow.step("prd").unwrap();
        assert_eq!(claude(prd).model(), &model("claude-opus-4-6"));
        assert_eq!(claude(prd).effort().as_str(), "low");
        let code = workflow.step("code").unwrap();
        assert_eq!(claude(code).model(), &model("claude-sonnet-5-5"));
        assert_eq!(claude(code).effort().as_str(), "high");
    }

    #[test]
    fn default_model_and_effort_apply_independently() {
        let workflow = parse(&format!(
            "[properties]\nclaude.model = \"claude-opus-4-6\"\n\n{}",
            "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\nclaude.effort = \"medium\"\n\n[[steps]]\nname = \"b\"\nclaude.prompt = \"Hi\"\nclaude.model = \"opus\"\n"
        ));

        assert_eq!(
            claude(&workflow.steps()[0]).model(),
            &model("claude-opus-4-6")
        );
        assert_eq!(claude(&workflow.steps()[0]).effort().as_str(), "medium");
        assert_eq!(claude(&workflow.steps()[1]).model(), &model("opus"));
        assert_eq!(claude(&workflow.steps()[1]).effort().as_str(), "xhigh");
    }

    #[test]
    fn default_model_is_kept_exactly_as_written() {
        for name in [
            "claude-opus-6-0",
            "opus",
            "CLAUDE-OPUS-4-6",
            " claude-opus-5-5 ",
        ] {
            let workflow = parse(&with_properties(&format!("claude.model = \"{name}\"")));

            assert_eq!(claude(&workflow.steps()[0]).model().as_str(), name);
            assert!(workflow.properties().is_empty());
        }
    }

    #[test]
    fn accepts_any_non_blank_effort_in_properties() {
        for effort in ["low", "max", "turbo", "Max"] {
            let workflow = parse(&with_properties(&format!("claude.effort = \"{effort}\"")));

            assert_eq!(claude(&workflow.steps()[0]).effort().as_str(), effort);
            assert!(workflow.properties().is_empty());
        }
    }

    #[test]
    fn executor_defaults_are_written_as_dotted_keys_or_tables() {
        for properties in [
            "claude.model = \"claude-opus-5-5\"\nclaude.effort = \"high\"\ncodex.model = \"m1\"\ncodex.effort = \"high\"",
            "[properties.claude]\nmodel = \"claude-opus-5-5\"\neffort = \"high\"\n\n[properties.codex]\nmodel = \"m1\"\neffort = \"high\"",
        ] {
            let workflow = parse(&format!(
                "[properties]\n{properties}\n\n{}{}",
                step("review", "Hi"),
                "[[steps]]\nname = \"implement\"\ncodex.prompt = \"Do it\"\n"
            ));

            let review = claude(workflow.step("review").unwrap());
            assert_eq!(review.model().as_str(), "claude-opus-5-5");
            assert_eq!(review.effort().as_str(), "high");
            let implement = codex(workflow.step("implement").unwrap());
            assert_eq!(implement.model().map(Model::as_str), Some("m1"));
            assert_eq!(implement.effort().map(Effort::as_str), Some("high"));
            assert!(workflow.properties().is_empty(), "{properties}");
        }
    }

    #[test]
    fn executor_defaults_apply_only_to_their_executor() {
        let workflow = parse(&format!(
            "[properties]\nclaude.model = \"t1\"\nclaude.effort = \"low\"\n\n{}{}",
            step("review", "Hi"),
            "[[steps]]\nname = \"implement\"\ncodex.prompt = \"Do it\"\n"
        ));

        let implement = codex(workflow.step("implement").unwrap());
        assert_eq!(implement.model(), None);
        assert_eq!(implement.effort(), None);
    }

    #[test]
    fn empty_executor_defaults_keep_the_built_in_defaults() {
        let workflow = parse(&with_properties("claude = {}\ncodex = {}"));

        assert_eq!(
            claude(&workflow.steps()[0]).model().as_str(),
            "claude-opus-5-5"
        );
        assert_eq!(claude(&workflow.steps()[0]).effort().as_str(), "xhigh");
        assert!(workflow.properties().is_empty());
    }

    #[test]
    fn free_text_efforts_load_in_properties() {
        let workflow = parse(&with_properties(
            "claude.effort = \"turbo\"\ncodex.effort = \"minimal\"",
        ));

        assert_eq!(claude(&workflow.steps()[0]).effort().as_str(), "turbo");
    }

    #[test]
    fn permission_mode_in_properties_is_an_ordinary_property() {
        let workflow = parse(&with_properties("permission_mode = \"plan\""));

        assert_eq!(
            workflow.properties(),
            &json_object(json!({"permission_mode": "plan"}))
        );
        assert_eq!(
            claude(&workflow.steps()[0]).permission_mode().as_str(),
            "auto"
        );
    }

    #[test]
    fn converts_every_json_compatible_toml_value() {
        let workflow = parse(&format!(
            "{}\n[properties]\n{}\n\n[properties.repo]\nremote = \"origin\"\n\n[properties.repo.ci]\nretries = 3\n",
            step("prd", "Hi"),
            "text = \"x\"\ncount = 3\nratio = 1.5\ndone = true\ntags = [\"a\", 2, [false]]\ninline = { a = { b = \"c\" } }\nlist = [{ name = \"x\" }]",
        ));

        assert_eq!(
            workflow.properties(),
            &json_object(json!({
                "text": "x",
                "count": 3,
                "ratio": 1.5,
                "done": true,
                "tags": ["a", 2, [false]],
                "inline": {"a": {"b": "c"}},
                "list": [{"name": "x"}],
                "repo": {"remote": "origin", "ci": {"retries": 3}},
            }))
        );
    }

    #[test]
    fn keeps_any_default_git_worktree_as_an_ordinary_property() {
        for (value, json) in [
            ("\"shared\"", json!("shared")),
            ("\"-x\"", json!("-x")),
            ("1", json!(1)),
        ] {
            let workflow = parse(&with_properties(&format!("git_worktree = {value}")));

            assert_eq!(
                workflow.properties(),
                &json_object(json!({ "git_worktree": json })),
                "{value}"
            );
        }
    }

    #[test]
    fn keeps_a_default_target_worktree() {
        for (properties, json) in [
            (
                "git = { target_worktree = \"/work/wt\" }",
                json!({"git": {"target_worktree": "/work/wt"}}),
            ),
            (
                "[properties.git]\ntarget_worktree = \"../wt\"",
                json!({"git": {"target_worktree": "../wt"}}),
            ),
            ("git = {}", json!({"git": {}})),
        ] {
            assert_eq!(
                parse(&with_properties(properties)).properties(),
                &json_object(json),
                "{properties}"
            );
        }
    }

    #[test]
    fn nested_model_effort_and_garage_keys_are_ordinary_properties() {
        let workflow = parse(&with_properties(
            "[properties.review]\nmodel = 4\neffort = \"extreme\"\ngarage = 1\ngit_worktree = 1\nclaude = 1",
        ));

        assert_eq!(
            workflow.properties(),
            &json_object(json!({
                "review": {"model": 4, "effort": "extreme", "garage": 1, "git_worktree": 1, "claude": 1}
            }))
        );
        assert_eq!(
            claude(&workflow.steps()[0]).model(),
            &model("claude-opus-5-5")
        );
    }

    #[test]
    fn rejects_blank_and_non_string_executor_defaults() {
        for (properties, key, shown) in [
            ("claude.model = \"\"", "claude.model", "\"\""),
            ("claude.model = \"  \"", "claude.model", "\"  \""),
            ("codex.model = true", "codex.model", "true"),
            ("claude.effort = \"\"", "claude.effort", "\"\""),
            ("codex.effort = 3", "codex.effort", "3"),
            ("codex.effort = [\"low\"]", "codex.effort", "[\"low\"]"),
        ] {
            assert_eq!(
                property_violations(properties),
                [invalid(
                    key,
                    PropertyProblem::NotNonBlankString(shown.to_owned())
                )],
                "{properties}"
            );
        }
        assert_eq!(
            property_violations("claude.effort = \"\"\ncodex.effort = 3"),
            [
                invalid(
                    "claude.effort",
                    PropertyProblem::NotNonBlankString("\"\"".to_owned())
                ),
                invalid(
                    "codex.effort",
                    PropertyProblem::NotNonBlankString("3".to_owned())
                ),
            ]
        );
        assert_eq!(
            property_violations("claude.model = \" \"")[0].to_string(),
            "properties.claude.model: expected a non-blank string, got \" \""
        );
    }

    #[test]
    fn rejects_executor_defaults_that_are_not_tables_or_hold_other_keys() {
        for (properties, key, problem, message) in [
            (
                "claude = \"x\"",
                "claude",
                PropertyProblem::NotTable("\"x\"".to_owned()),
                "properties.claude: expected a table, got \"x\"",
            ),
            (
                "codex.sandbox = \"read-only\"",
                "codex.sandbox",
                PropertyProblem::UnknownAgentKey(Agent::Codex),
                "properties.codex.sandbox: 'codex' may hold only 'model' and 'effort'",
            ),
            (
                "claude.permission_mode = \"plan\"",
                "claude.permission_mode",
                PropertyProblem::UnknownAgentKey(Agent::Claude),
                "properties.claude.permission_mode: 'claude' may hold only 'model' and 'effort'",
            ),
        ] {
            let violations = property_violations(properties);

            assert_eq!(violations, [invalid(key, problem)], "{properties}");
            assert_eq!(violations[0].to_string(), message, "{properties}");
        }
    }

    #[test]
    fn rejects_flat_model_and_effort_pointing_to_the_claude_keys() {
        for (properties, key, replacement) in [
            ("model = \"claude-opus-5-5\"", "model", "claude.model"),
            ("model = 4", "model", "claude.model"),
            ("effort = \"high\"", "effort", "claude.effort"),
        ] {
            let violations = property_violations(properties);

            assert_eq!(
                violations,
                [invalid(
                    key,
                    PropertyProblem::Unsupported(replacement.to_owned())
                )],
                "{properties}"
            );
            assert_eq!(
                violations[0].to_string(),
                format!("properties.{key}: no longer supported, use '{replacement}'")
            );
        }
        assert!(
            parse(&with_properties("claude.model = \"x\""))
                .properties()
                .is_empty()
        );
    }

    #[test]
    fn rejects_reserved_garage_key() {
        for properties in ["garage = \"x\"", "[properties.garage]\ntask_id = 1"] {
            let violations = property_violations(properties);

            assert_eq!(
                violations,
                [invalid("garage", PropertyProblem::Reserved)],
                "{properties}"
            );
            assert_eq!(
                violations[0].to_string(),
                "properties.garage: the 'garage' key is reserved for Garage"
            );
        }
    }

    #[test]
    fn rejects_keys_equal_to_step_names() {
        let source = format!(
            "{}{}[properties.prd]\nclaude.model = \"claude-fable-5-1\"\n\n[properties]\nPRD = 1\n",
            step("code", "Hi"),
            step("prd", "Hi"),
        );

        let violations = violations(&source);

        assert_eq!(violations, [invalid("prd", PropertyProblem::StepName(2))]);
        assert_eq!(
            violations[0].to_string(),
            "properties.prd: key is the name of step #2; set the settings of a step in the step itself"
        );
        assert_eq!(
            property_violations("prd = \"draft\""),
            [invalid("prd", PropertyProblem::StepName(1))]
        );
    }

    #[test]
    fn rejects_invalid_default_git_properties() {
        for (properties, key, problem, message) in [
            (
                "git = \"x\"",
                "git",
                PropertyProblem::NotTable("\"x\"".to_owned()),
                "properties.git: expected a table, got \"x\"",
            ),
            (
                "git = { branch = \"main\" }",
                "git.branch",
                PropertyProblem::UnknownGitKey,
                "properties.git.branch: 'git' may hold only 'target_worktree'",
            ),
            (
                "git = { target_worktree = \"\" }",
                "git.target_worktree",
                PropertyProblem::NotNonBlankString("\"\"".to_owned()),
                "properties.git.target_worktree: expected a non-blank string, got \"\"",
            ),
            (
                "git = { target_worktree = \" \" }",
                "git.target_worktree",
                PropertyProblem::NotNonBlankString("\" \"".to_owned()),
                "properties.git.target_worktree: expected a non-blank string, got \" \"",
            ),
            (
                "git = { target_worktree = \"a\\u0000b\" }",
                "git.target_worktree",
                PropertyProblem::NotNonBlankString("\"a\\u0000b\"".to_owned()),
                "properties.git.target_worktree: expected a non-blank string, got \"a\\u0000b\"",
            ),
            (
                "git = { target_worktree = 1 }",
                "git.target_worktree",
                PropertyProblem::NotNonBlankString("1".to_owned()),
                "properties.git.target_worktree: expected a non-blank string, got 1",
            ),
        ] {
            let violations = property_violations(properties);

            assert_eq!(violations, [invalid(key, problem)], "{properties}");
            assert_eq!(violations[0].to_string(), message, "{properties}");
        }
    }

    #[test]
    fn reports_git_property_violations_together_with_the_others() {
        let violations = property_violations("git = \"x\"\nclaude.model = \" \"");

        assert_eq!(
            violations,
            [
                invalid(
                    "claude.model",
                    PropertyProblem::NotNonBlankString("\" \"".to_owned())
                ),
                invalid("git", PropertyProblem::NotTable("\"x\"".to_owned())),
            ]
        );
    }

    #[test]
    fn rejects_date_and_time_values_naming_their_path() {
        let cases = [
            ("released = 2026-01-01", "released"),
            ("at = 07:32:00", "at"),
            ("at = 1979-05-27T07:32:00Z", "at"),
            ("claude.model = 2026-01-01", "claude.model"),
            ("dates = [1, 2026-01-01]", "dates[1]"),
            ("[properties.repo]\nreleased = 2026-01-01", "repo.released"),
            ("list = [{ a = [2026-01-01] }]", "list[0].a[0]"),
        ];

        for (properties, key) in cases {
            assert_eq!(
                property_violations(properties),
                [invalid(key, PropertyProblem::Datetime)],
                "{properties}"
            );
        }
        assert_eq!(
            property_violations("released = 2026-01-01")[0].to_string(),
            "properties.released: date and time values have no JSON equivalent"
        );
    }

    #[test]
    fn rejects_non_finite_floats() {
        for value in ["nan", "inf", "-inf"] {
            assert_eq!(
                property_violations(&format!("ratio = {value}")),
                [invalid("ratio", PropertyProblem::NonFiniteFloat)],
                "{value}"
            );
        }
    }

    #[test]
    fn rejects_properties_that_are_not_a_table() {
        let message = parse_error(&format!("properties = 1\n{}", step("a", "Hi")));

        assert!(message.contains("invalid type"), "{message}");
    }

    #[test]
    fn reports_property_violations_together_with_step_violations() {
        let source = format!(
            "[properties]\nclaude.model = \"\"\neffort = \"high\"\ngarage = 1\nreleased = 2026-01-01\n\n{}{}",
            step("greeting", "Hi"),
            step("greeting", "Hi again"),
        );

        assert_eq!(
            violations(&source),
            [
                invalid(
                    "claude.model",
                    PropertyProblem::NotNonBlankString("\"\"".to_owned())
                ),
                invalid(
                    "effort",
                    PropertyProblem::Unsupported("claude.effort".to_owned())
                ),
                invalid("garage", PropertyProblem::Reserved),
                invalid("released", PropertyProblem::Datetime),
                Violation::DuplicateName {
                    step: at(2, "greeting"),
                    first: 1,
                },
            ]
        );
    }

    #[test]
    fn reports_property_violations_of_a_workflow_without_steps() {
        assert_eq!(
            violations("[properties]\ngarage = 1\n"),
            [
                invalid("garage", PropertyProblem::Reserved),
                Violation::NoSteps
            ]
        );
    }

    #[test]
    fn invalid_properties_error_names_the_key_in_the_file_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bad.toml");
        fs::write(&path, with_properties("model = 4")).unwrap();

        let message = Workflow::load(&path).unwrap_err().to_string();

        assert_eq!(
            message,
            format!(
                "workflow file '{}' is invalid:\n  properties.model: no longer supported, use 'claude.model'",
                path.display()
            )
        );
    }

    #[test]
    fn unreadable_files_are_read_errors_naming_the_path() {
        let dir = TempDir::new().unwrap();
        let not_utf8 = dir.path().join("latin1.toml");
        fs::write(&not_utf8, b"name = \"\xff\"\n").unwrap();
        let unreadable = dir.path().join("secret.toml");
        fs::write(&unreadable, EXAMPLE).unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        let mut paths = vec![
            dir.path().join("missing.toml"),
            dir.path().to_owned(),
            not_utf8,
        ];
        if fs::read(&unreadable).is_err() {
            paths.push(unreadable);
        }

        for path in paths {
            let err = Workflow::load(&path).unwrap_err();

            assert!(
                matches!(&err, WorkflowError::Read { path: reported, .. } if *reported == path),
                "{err:?}"
            );
            assert!(err.to_string().contains(path.to_str().unwrap()), "{err}");
        }
    }

    fn with_queues(queues: &str) -> String {
        format!("[[steps]]\nname = \"run_tests\"\nclaude.prompt = \"Hi\"\nqueues = {queues}\n")
    }

    #[test]
    fn steps_without_queues_have_none() {
        let workflow = parse(EXAMPLE);

        for step in workflow.steps() {
            assert!(step.queues().is_empty(), "{}", step.name());
        }
        assert_eq!(
            parse(&with_queues("[]")).steps()[0].queues(),
            [] as [String; 0]
        );
    }

    #[test]
    fn parses_queues_as_unrendered_templates_in_declared_order() {
        let workflow = parse(&with_queues(
            r#"["tests", "{{ git.worktree }}-code", "tests"]"#,
        ));

        assert_eq!(
            workflow.steps()[0].queues(),
            ["tests", "{{ git.worktree }}-code", "tests"]
        );
    }

    #[test]
    fn rejects_queues_that_are_not_an_array() {
        for (value, value_type) in [
            ("\"tests\"", "string"),
            ("1", "integer"),
            ("{ a = 1 }", "table"),
        ] {
            let violations = violations(&with_queues(value));

            assert_eq!(
                violations,
                [Violation::QueuesNotArray {
                    step: at(1, "run_tests"),
                    value_type,
                }],
                "{value}"
            );
            assert_eq!(
                violations[0].to_string(),
                format!(
                    "step #1 'run_tests': queues must be an array of strings, got {value_type}"
                )
            );
        }
    }

    #[test]
    fn rejects_queue_entries_that_are_not_strings() {
        let violations = violations(&with_queues(r#"["tests", 1, true, ["a"]]"#));

        assert_eq!(
            violations,
            [
                Violation::QueueNotString {
                    step: at(1, "run_tests"),
                    position: 2,
                    value_type: "integer",
                },
                Violation::QueueNotString {
                    step: at(1, "run_tests"),
                    position: 3,
                    value_type: "boolean",
                },
                Violation::QueueNotString {
                    step: at(1, "run_tests"),
                    position: 4,
                    value_type: "array",
                },
            ]
        );
        assert_eq!(
            violations[0].to_string(),
            "step #1 'run_tests': queue #2 must be a string, got integer"
        );
    }

    #[test]
    fn rejects_blank_queue_entries() {
        let violations = violations(&with_queues(r#"["", "tests", "  \t"]"#));

        assert_eq!(
            violations,
            [
                Violation::BlankQueue {
                    step: at(1, "run_tests"),
                    position: 1,
                },
                Violation::BlankQueue {
                    step: at(1, "run_tests"),
                    position: 3,
                },
            ]
        );
        assert_eq!(
            violations[0].to_string(),
            "step #1 'run_tests': queue #1 must contain a non-whitespace character"
        );
    }

    #[test]
    fn rejects_queue_entries_with_invalid_template_syntax() {
        let violations = violations(&with_queues(r#"["{{ git.worktree"]"#));

        assert_eq!(violations.len(), 1);
        assert!(
            matches!(
                &violations[0],
                Violation::InvalidQueueTemplate { step, queue, .. }
                    if *step == at(1, "run_tests") && queue == "{{ git.worktree"
            ),
            "{violations:?}"
        );
        let message = violations[0].to_string();
        assert!(
            message.starts_with(
                "step #1 'run_tests': queue '{{ git.worktree' has invalid template syntax: "
            ),
            "{message}"
        );
    }

    #[test]
    fn reports_queue_violations_together_with_other_violations() {
        let source = [
            "[properties]\nclaude.model = \"\"\n\n".to_owned(),
            step("greeting", "Hi"),
            step("greeting", "Hi again"),
            "[[steps]]\nname = \"work\"\nclaude.prompt = \"Do it\"\nqueues = \"tests\"\n\n".to_owned(),
            "[[steps]]\nname = \"check\"\nclaude.prompt = \"Check\"\nqueues = [1, \"\"]\nclaude.effort = true\n\n".to_owned(),
        ]
        .concat();

        assert_eq!(
            violations(&source),
            [
                Violation::InvalidProperty {
                    key: "claude.model".to_owned(),
                    problem: PropertyProblem::NotNonBlankString("\"\"".to_owned()),
                },
                Violation::DuplicateName {
                    step: at(2, "greeting"),
                    first: 1,
                },
                Violation::QueuesNotArray {
                    step: at(3, "work"),
                    value_type: "string",
                },
                Violation::EffortNotString {
                    step: at(4, "check"),
                    value_type: "boolean",
                },
                Violation::QueueNotString {
                    step: at(4, "check"),
                    position: 1,
                    value_type: "integer",
                },
                Violation::BlankQueue {
                    step: at(4, "check"),
                    position: 2,
                },
            ]
        );
    }

    const EXECUTORS: &str = r#"
[properties]
claude.model = "claude-opus-4-6"
claude.effort = "low"

[[steps]]
name = "prd"

[steps.claude]
prompt = "/prd {{ proposal_path }}"

[[steps]]
name = "implement_prd"
dependencies = ["prd"]

[steps.claude]
model = "claude-opus-5-5"
effort = "medium"
prompt = "/implement-prd {{ prd_path }}"

[[steps]]
name = "verify_quality"
dependencies = ["implement_prd"]
queues = ["{{ git.target_branch }}"]

[steps.cmd]
cmd = "git checkout {{ git.target_branch }} && ./scripts/verify.sh"

[[steps]]
name = "fast_development"
dependencies = ["prd", "implement_prd", "verify_quality"]
"#;

    fn cmd_step(cmd: &str) -> String {
        format!("[[steps]]\nname = \"a\"\n\n[steps.cmd]\ncmd = {cmd}\n")
    }

    #[test]
    fn parses_claude_cmd_and_grouping_steps() {
        let workflow = parse(EXECUTORS);

        let prd = workflow.step("prd").unwrap();
        assert_eq!(claude(prd).prompt(), "/prd {{ proposal_path }}");
        assert_eq!(claude(prd).model(), &model("claude-opus-4-6"));
        assert_eq!(claude(prd).effort().as_str(), "low");
        let implement = workflow.step("implement_prd").unwrap();
        assert_eq!(claude(implement).prompt(), "/implement-prd {{ prd_path }}");
        assert_eq!(claude(implement).model(), &model("claude-opus-5-5"));
        assert_eq!(claude(implement).effort().as_str(), "medium");
        assert_eq!(implement.dependencies(), ["prd"]);
        let verify = workflow.step("verify_quality").unwrap();
        let Some(StepExecutor::Cmd(cmd)) = verify.executor() else {
            panic!("expected a cmd step, got {verify:?}");
        };
        assert_eq!(
            cmd.cmd(),
            "git checkout {{ git.target_branch }} && ./scripts/verify.sh"
        );
        assert_eq!(verify.queues(), ["{{ git.target_branch }}"]);
        let group = workflow.step("fast_development").unwrap();
        assert_eq!(group.executor(), None);
        assert_eq!(
            group.dependencies(),
            ["prd", "implement_prd", "verify_quality"]
        );
        assert_eq!(
            dependency_names(&workflow, "fast_development"),
            ["prd", "implement_prd", "verify_quality"]
        );
    }

    #[test]
    fn accepts_executor_blocks_as_inline_and_dotted_tables() {
        let workflow = parse(
            "[[steps]]\nname = \"a\"\nclaude = { prompt = \"Hi\", effort = \"high\" }\n\n[[steps]]\nname = \"b\"\ncmd.cmd = \"echo hi\"\n",
        );

        assert_eq!(claude(&workflow.steps()[0]).effort().as_str(), "high");
        assert_eq!(
            workflow.steps()[1].executor(),
            Some(&StepExecutor::Cmd(CmdStep {
                cmd: "echo hi".to_owned()
            }))
        );
    }

    #[test]
    fn keeps_cmd_byte_for_byte() {
        let workflow = parse(&cmd_step(r#""echo 'Hello, \"$ENV_GREETING\"!'  ""#));

        let Some(StepExecutor::Cmd(cmd)) = workflow.steps()[0].executor() else {
            panic!("expected a cmd step");
        };
        assert_eq!(cmd.cmd(), "echo 'Hello, \"$ENV_GREETING\"!'  ");
    }

    #[test]
    fn rejects_old_step_level_claude_keys() {
        for key in ["prompt", "model", "effort"] {
            let message = parse_error(&format!(
                "[[steps]]\nname = \"a\"\n{key} = \"x\"\n\n[steps.claude]\nprompt = \"Hi\"\n"
            ));

            assert!(
                message.contains(&format!("unknown field `{key}`")),
                "{key}: {message}"
            );
        }
        let message = parse_error("[[steps]]\nname = \"a\"\nprompt = \"Hi\"\n");
        assert!(message.contains("unknown field `prompt`"), "{message}");
    }

    #[test]
    fn rejects_steps_with_more_than_one_executor() {
        for executors in [
            "claude.prompt = \"Hi\"\ncmd.cmd = \"echo hi\"",
            "codex.prompt = \"Hi\"\nclaude.prompt = \"Hi\"",
            "codex.prompt = \"Hi\"\ncmd.cmd = \"echo hi\"",
            "codex.prompt = \"Hi\"\nclaude.prompt = \"Hi\"\ncmd.cmd = \"echo hi\"",
        ] {
            let violations = violations(&format!("[[steps]]\nname = \"a\"\n{executors}\n"));

            assert_eq!(
                violations,
                [Violation::MultipleExecutors(at(1, "a"))],
                "{executors}"
            );
            assert_eq!(
                violations[0].to_string(),
                "step #1 'a': step has more than one of [steps.claude], [steps.codex] and [steps.cmd]; a step has at most one executor"
            );
        }
    }

    #[test]
    fn rejects_missing_cmd() {
        let violations = violations("[[steps]]\nname = \"a\"\n\n[steps.cmd]\n");

        assert_eq!(violations, [Violation::MissingCmd(at(1, "a"))]);
        assert_eq!(
            violations[0].to_string(),
            "step #1 'a': cmd is required in [steps.cmd]"
        );
    }

    #[test]
    fn rejects_blank_cmd() {
        for cmd in ["\"\"", "\"  \"", "\"\\n\\t\""] {
            let violations = violations(&cmd_step(cmd));

            assert_eq!(violations, [Violation::BlankCmd(at(1, "a"))], "{cmd}");
            assert_eq!(
                violations[0].to_string(),
                "step #1 'a': cmd must contain a non-whitespace character"
            );
        }
    }

    #[test]
    fn rejects_non_string_cmd() {
        for (cmd, value_type) in [
            ("5", "integer"),
            ("[\"echo\"]", "array"),
            ("true", "boolean"),
        ] {
            let violations = violations(&cmd_step(cmd));

            assert_eq!(
                violations,
                [Violation::CmdNotString {
                    step: at(1, "a"),
                    value_type,
                }],
                "{cmd}"
            );
        }
        assert_eq!(
            violations(&cmd_step("5"))[0].to_string(),
            "step #1 'a': cmd must be a string, got integer"
        );
    }

    #[test]
    fn rejects_cmd_with_invalid_template_syntax() {
        let violations = violations(&cmd_step("\"{{ x\""));

        assert_eq!(violations.len(), 1);
        assert!(
            matches!(&violations[0], Violation::InvalidCmdTemplate { step, .. } if *step == at(1, "a")),
            "{violations:?}"
        );
        let message = violations[0].to_string();
        assert!(
            message.starts_with("step #1 'a': cmd has invalid template syntax: "),
            "{message}"
        );
    }

    #[test]
    fn reports_cmd_violations_together_with_other_violations() {
        let source = [
            "[properties]\neffort = \"extreme\"\n\n".to_owned(),
            "[[steps]]\nname = \"missing\"\n\n[steps.cmd]\n\n".to_owned(),
            "[[steps]]\nname = \"blank\"\n\n[steps.cmd]\ncmd = \"  \"\n\n".to_owned(),
            "[[steps]]\nname = \"number\"\ndependencies = [\"nowhere\"]\n\n[steps.cmd]\ncmd = 5\n\n"
                .to_owned(),
            "[[steps]]\nname = \"template\"\n\n[steps.cmd]\ncmd = \"{{ x\"\n\n".to_owned(),
            "[[steps]]\nname = \"both\"\nclaude.prompt = \"Hi\"\ncmd.cmd = \"echo\"\n\n".to_owned(),
            step("blank", "Hi"),
        ]
        .concat();

        let violations = violations(&source);

        assert_eq!(violations.len(), 8, "{violations:?}");
        assert_eq!(
            violations[..5],
            [
                invalid(
                    "effort",
                    PropertyProblem::Unsupported("claude.effort".to_owned())
                ),
                Violation::MissingCmd(at(1, "missing")),
                Violation::BlankCmd(at(2, "blank")),
                Violation::CmdNotString {
                    step: at(3, "number"),
                    value_type: "integer",
                },
                Violation::UnknownDependency {
                    step: at(3, "number"),
                    dependency: "nowhere".to_owned(),
                },
            ]
        );
        assert!(
            matches!(&violations[5], Violation::InvalidCmdTemplate { step, .. } if *step == at(4, "template")),
            "{violations:?}"
        );
        assert_eq!(
            violations[6..],
            [
                Violation::MultipleExecutors(at(5, "both")),
                Violation::DuplicateName {
                    step: at(6, "blank"),
                    first: 2,
                },
            ]
        );
    }

    #[test]
    fn grouping_step_has_no_executor() {
        let workflow = parse(
            &[
                step("a", "Hi"),
                "[[steps]]\nname = \"group\"\ndependencies = [\"a\"]\n".to_owned(),
            ]
            .concat(),
        );

        let group = workflow.step("group").unwrap();
        assert_eq!(group.executor(), None);
        assert_eq!(group.dependencies(), ["a"]);
        assert_eq!(group.queues(), [] as [String; 0]);
    }

    #[test]
    fn grouping_step_may_list_queues_under_the_usual_rules() {
        let workflow = parse("[[steps]]\nname = \"group\"\nqueues = [\"tests\"]\n");

        assert_eq!(workflow.steps()[0].executor(), None);
        assert_eq!(workflow.steps()[0].queues(), ["tests"]);
        assert_eq!(
            violations("[[steps]]\nname = \"group\"\nqueues = [\"\"]\n"),
            [Violation::BlankQueue {
                step: at(1, "group"),
                position: 1,
            }]
        );
    }

    #[test]
    fn dependency_rules_apply_to_grouping_and_cmd_steps() {
        let violations = violations(
            "[[steps]]\nname = \"group\"\ndependencies = [\"run\", \"nowhere\"]\n\n[[steps]]\nname = \"run\"\ndependencies = [\"group\"]\ncmd.cmd = \"echo\"\n",
        );

        assert_eq!(
            violations,
            [
                Violation::UnknownDependency {
                    step: at(1, "group"),
                    dependency: "nowhere".to_owned(),
                },
                Violation::DependencyCycle(vec!["group".to_owned(), "run".to_owned()]),
            ]
        );
    }

    const HOOKS: &str = r#"
[[steps]]
name = "review_spec"
before = ["prepare_environment", "checkout_branch", "detect_spec"]
when = ["spec.exists == 'true'"]
after = ["log_changes", "verify_review"]
[steps.claude]
prompt = "/review-spec {{ spec_file }}"

[[steps]]
name = "prepare_environment"
cmd.cmd = "./prepare.sh"

[[steps]]
name = "checkout_branch"
cmd.cmd = "git checkout"

[[steps]]
name = "detect_spec"
cmd.cmd = "./detect.sh"

[[steps]]
name = "log_changes"
dependencies = ["detect_spec"]

[[steps]]
name = "verify_review"
before = ["detect_spec", "detect_spec"]
claude.prompt = "/verify"

[[steps]]
name = "create_worktree"
when = ["git_worktree is defined"]
cmd.cmd = "git worktree add '.claude/worktrees/{{ git_worktree }}'"
"#;

    fn with_hooks(keys: &str) -> String {
        format!(
            "[[steps]]\nname = \"a\"\n{keys}\n\n[[steps]]\nname = \"verify\"\ncmd.cmd = \"x\"\n"
        )
    }

    #[test]
    fn parses_hooks_and_conditions_in_declared_order() {
        let workflow = parse(HOOKS);

        let review = workflow.step("review_spec").unwrap();
        assert_eq!(
            review.before(),
            ["prepare_environment", "checkout_branch", "detect_spec"]
        );
        assert_eq!(review.when(), ["spec.exists == 'true'"]);
        assert_eq!(review.after(), ["log_changes", "verify_review"]);
        assert_eq!(
            workflow.step("verify_review").unwrap().before(),
            ["detect_spec", "detect_spec"]
        );
        assert_eq!(
            workflow.step("create_worktree").unwrap().when(),
            ["git_worktree is defined"]
        );
    }

    #[test]
    fn steps_without_hooks_and_conditions_have_none() {
        let workflow = parse(EXECUTORS);

        for step in workflow.steps() {
            assert!(step.before().is_empty(), "{}", step.name());
            assert!(step.when().is_empty(), "{}", step.name());
            assert!(step.after().is_empty(), "{}", step.name());
        }
        let empty = parse(&with_hooks("before = []\nwhen = []\nafter = []"));
        let step = empty.step("a").unwrap();
        assert!(step.before().is_empty() && step.when().is_empty() && step.after().is_empty());
    }

    #[test]
    fn hooks_are_not_dependencies() {
        let workflow = parse(HOOKS);

        assert_eq!(
            dependency_names(&workflow, "review_spec"),
            Vec::<String>::new()
        );
        assert_eq!(dependency_names(&workflow, "log_changes"), ["detect_spec"]);
    }

    #[test]
    fn rejects_unknown_hooks_together_with_other_violations() {
        let source = [
            "[[steps]]\nname = \"a\"\nbefore = [\"missing\", \"b\"]\nafter = [\"gone\"]\nclaude.prompt = \"\"\n\n".to_owned(),
            step("b", "Hi"),
        ]
        .concat();

        let violations = violations(&source);

        assert_eq!(
            violations,
            [
                Violation::BlankPrompt(at(1, "a")),
                Violation::UnknownHook {
                    step: at(1, "a"),
                    kind: HookKind::Before,
                    hook: "missing".to_owned(),
                },
                Violation::UnknownHook {
                    step: at(1, "a"),
                    kind: HookKind::After,
                    hook: "gone".to_owned(),
                },
            ]
        );
        assert_eq!(
            violations[1].to_string(),
            "step #1 'a': before hook 'missing' does not match any step name"
        );
        assert_eq!(
            violations[2].to_string(),
            "step #1 'a': after hook 'gone' does not match any step name"
        );
    }

    #[test]
    fn rejects_hooks_that_are_not_an_array_of_strings() {
        let found = violations(&with_hooks("after = \"verify\"\nbefore = [\"verify\", 1]"));

        assert_eq!(
            found,
            [
                Violation::HookNotString {
                    step: at(1, "a"),
                    kind: HookKind::Before,
                    position: 2,
                    value_type: "integer",
                },
                Violation::HooksNotArray {
                    step: at(1, "a"),
                    kind: HookKind::After,
                    value_type: "string",
                },
            ]
        );
        assert_eq!(
            found[0].to_string(),
            "step #1 'a': before hook #2 must be a string, got integer"
        );
        assert_eq!(
            found[1].to_string(),
            "step #1 'a': after must be an array of step names, got string"
        );
        assert_eq!(
            violations(&with_hooks("after = [1]")),
            [Violation::HookNotString {
                step: at(1, "a"),
                kind: HookKind::After,
                position: 1,
                value_type: "integer",
            }]
        );
    }

    #[test]
    fn rejects_hook_cycles_naming_the_steps() {
        let found = violations(
            "[[steps]]\nname = \"a\"\nbefore = [\"b\"]\n\n[[steps]]\nname = \"b\"\nafter = [\"a\"]\ncmd.cmd = \"x\"\n",
        );

        assert_eq!(
            found,
            [Violation::HookCycle(vec!["a".to_owned(), "b".to_owned()])]
        );
        assert_eq!(
            found[0].to_string(),
            "hooks form a cycle: 'a' -> 'b' -> 'a'"
        );
        assert_eq!(
            violations("[[steps]]\nname = \"a\"\nbefore = [\"a\"]\n"),
            [Violation::HookCycle(vec!["a".to_owned()])]
        );
    }

    #[test]
    fn hooks_and_dependencies_on_the_same_steps_are_no_cycle() {
        let workflow = parse(
            "[[steps]]\nname = \"a\"\nbefore = [\"b\"]\n\n[[steps]]\nname = \"b\"\ndependencies = [\"a\"]\ncmd.cmd = \"x\"\n",
        );

        assert_eq!(workflow.step("a").unwrap().before(), ["b"]);
    }

    #[test]
    fn rejects_blank_and_invalid_conditions() {
        let violations = violations(&with_hooks(
            "when = [\"  \", \"spec.exists ==\", \"ok\", 1]",
        ));

        assert_eq!(violations.len(), 3, "{violations:?}");
        assert_eq!(
            violations[0],
            Violation::BlankCondition {
                step: at(1, "a"),
                position: 1,
            }
        );
        assert!(
            matches!(
                &violations[1],
                Violation::InvalidCondition { step, condition, .. }
                    if *step == at(1, "a") && condition == "spec.exists =="
            ),
            "{violations:?}"
        );
        assert_eq!(
            violations[2],
            Violation::ConditionNotString {
                step: at(1, "a"),
                position: 4,
                value_type: "integer",
            }
        );
        assert_eq!(
            violations[0].to_string(),
            "step #1 'a': condition #1 must contain a non-whitespace character"
        );
        assert!(
            violations[1].to_string().starts_with(
                "step #1 'a': condition 'spec.exists ==' has invalid expression syntax: "
            ),
            "{}",
            violations[1]
        );
    }

    #[test]
    fn rejects_conditions_that_are_not_an_array() {
        let violations = violations(&with_hooks("when = \"ok\""));

        assert_eq!(
            violations,
            [Violation::ConditionsNotArray {
                step: at(1, "a"),
                value_type: "string",
            }]
        );
        assert_eq!(
            violations[0].to_string(),
            "step #1 'a': when must be an array of strings, got string"
        );
    }

    #[test]
    fn hook_and_condition_violations_are_reported_with_the_others() {
        let source = [
            "[properties]\neffort = \"extreme\"\n\n".to_owned(),
            "[[steps]]\nname = \"a\"\nbefore = [\"x\"]\nwhen = [\"\"]\ndependencies = [\"y\"]\n\n"
                .to_owned(),
            "[[steps]]\nname = \"b\"\nafter = [\"b\"]\nqueues = [\"\"]\n\n".to_owned(),
        ]
        .concat();

        assert_eq!(
            violations(&source),
            [
                Violation::InvalidProperty {
                    key: "effort".to_owned(),
                    problem: PropertyProblem::Unsupported("claude.effort".to_owned()),
                },
                Violation::UnknownDependency {
                    step: at(1, "a"),
                    dependency: "y".to_owned(),
                },
                Violation::UnknownHook {
                    step: at(1, "a"),
                    kind: HookKind::Before,
                    hook: "x".to_owned(),
                },
                Violation::BlankCondition {
                    step: at(1, "a"),
                    position: 1,
                },
                Violation::BlankQueue {
                    step: at(2, "b"),
                    position: 1,
                },
                Violation::HookCycle(vec!["b".to_owned()]),
            ]
        );
    }

    fn with_outputs(outputs: &str) -> String {
        format!("[[steps]]\nname = \"a\"\n{outputs}\ncmd.cmd = \"x\"\n")
    }

    fn output_problems(outputs: &str) -> Vec<(usize, OutputPropertyProblem)> {
        violations(&with_outputs(outputs))
            .into_iter()
            .map(|violation| match violation {
                Violation::InvalidOutputProperty {
                    step,
                    position,
                    problem,
                } => {
                    assert_eq!(step, at(1, "a"));
                    (position, problem)
                }
                other => panic!("unexpected violation {other:?}"),
            })
            .collect()
    }

    fn outputs(step: &Step) -> Vec<(String, OutputType, Option<&str>)> {
        step.output_properties()
            .iter()
            .map(|property| {
                (
                    property.key().to_string(),
                    property.output_type(),
                    property.description(),
                )
            })
            .collect()
    }

    const OUTPUTS: &str = r#"
[[steps]]
name = "resolve_target_branch"

[[steps.output_properties]]
name = "git_target_branch"
description = "Branch the pull request is merged into"

[[steps.output_properties]]
name = "review.has_issues"
type = "boolean"
description = "Whether the review found blocking issues"

[[steps.output_properties]]
name = "count"
type = "number"

[[steps.output_properties]]
name = "review.notes"
type = "string"

[steps.claude]
prompt = "Resolve the branch"

[[steps]]
name = "resolve_with_cmd"
output_properties = ["git_target_branch", "specs.proposal_path"]

[steps.cmd]
cmd = "x"

[[steps]]
name = "group"
output_properties = ["ignored"]
"#;

    #[test]
    fn parses_output_properties_as_names_and_tables() {
        let workflow = parse(OUTPUTS);

        assert_eq!(
            outputs(workflow.step("resolve_target_branch").unwrap()),
            [
                (
                    "git_target_branch".to_owned(),
                    OutputType::String,
                    Some("Branch the pull request is merged into")
                ),
                (
                    "review.has_issues".to_owned(),
                    OutputType::Boolean,
                    Some("Whether the review found blocking issues")
                ),
                ("count".to_owned(), OutputType::Number, None),
                ("review.notes".to_owned(), OutputType::String, None),
            ]
        );
        assert_eq!(
            outputs(workflow.step("resolve_with_cmd").unwrap()),
            [
                ("git_target_branch".to_owned(), OutputType::String, None),
                ("specs.proposal_path".to_owned(), OutputType::String, None),
            ]
        );
        let key = workflow
            .step("resolve_with_cmd")
            .unwrap()
            .output_properties()[1]
            .key();
        assert_eq!(key.parents(), ["specs"]);
        assert_eq!(key.name(), "proposal_path");
    }

    #[test]
    fn steps_without_output_properties_have_none() {
        let workflow = parse(EXECUTORS);

        for step in workflow.steps() {
            assert!(step.output_properties().is_empty(), "{}", step.name());
        }
        assert_eq!(
            parse(&with_outputs("output_properties = []"))
                .step("a")
                .unwrap()
                .output_properties(),
            []
        );
    }

    #[test]
    fn grouping_step_may_list_valid_output_properties() {
        let workflow = parse(OUTPUTS);

        let group = workflow.step("group").unwrap();
        assert_eq!(group.executor(), None);
        assert_eq!(group.output_properties().len(), 1);
    }

    #[test]
    fn grouping_step_with_an_invalid_output_property_is_rejected() {
        let found = violations("[[steps]]\nname = \"group\"\noutput_properties = [\"a.\"]\n");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].to_string(),
            "step #1 'group': output property #1: invalid property key 'a.': each '.'-separated part must be non-empty"
        );
    }

    #[test]
    fn rejects_output_property_names_that_set_property_rejects() {
        let found = output_problems(
            r#"output_properties = [".a", "a.", "a..b", "", "garage", "garage.key", { name = "x." }]"#,
        );

        let invalid = |key: &str| {
            OutputPropertyProblem::InvalidName(ParsePropertyKeyError {
                key: key.to_owned(),
            })
        };
        assert_eq!(
            found,
            [
                (1, invalid(".a")),
                (2, invalid("a.")),
                (3, invalid("a..b")),
                (4, invalid("")),
                (5, OutputPropertyProblem::ReservedName("garage".to_owned())),
                (
                    6,
                    OutputPropertyProblem::ReservedName("garage.key".to_owned())
                ),
                (7, invalid("x.")),
            ]
        );
        assert_eq!(
            Violation::InvalidOutputProperty {
                step: at(1, "a"),
                position: 6,
                problem: OutputPropertyProblem::ReservedName("garage.key".to_owned()),
            }
            .to_string(),
            "step #1 'a': output property #6: name 'garage.key' starts with 'garage', which is reserved for Garage"
        );
    }

    #[test]
    fn rejects_git_output_properties_other_than_a_string_target_worktree() {
        let found = output_problems(
            r#"output_properties = ["git", "git.branch", { name = "git.target_worktree", type = "boolean" }, { name = "git.target_worktree.x" }, "ok"]"#,
        );

        assert_eq!(
            found,
            [
                (1, OutputPropertyProblem::GitName("git".to_owned())),
                (2, OutputPropertyProblem::GitName("git.branch".to_owned())),
                (
                    3,
                    OutputPropertyProblem::TargetWorktreeType(OutputType::Boolean)
                ),
                (
                    4,
                    OutputPropertyProblem::GitName("git.target_worktree.x".to_owned())
                ),
            ]
        );
        assert_eq!(
            Violation::InvalidOutputProperty {
                step: at(1, "a"),
                position: 2,
                problem: OutputPropertyProblem::GitName("git.branch".to_owned()),
            }
            .to_string(),
            "step #1 'a': output property #2: name 'git.branch' starts with 'git', which may hold only 'git.target_worktree'"
        );
        assert_eq!(
            Violation::InvalidOutputProperty {
                step: at(1, "a"),
                position: 3,
                problem: OutputPropertyProblem::TargetWorktreeType(OutputType::Number),
            }
            .to_string(),
            "step #1 'a': output property #3: 'git.target_worktree' must have type 'string', got 'number'"
        );
    }

    #[test]
    fn accepts_git_target_worktree_as_a_string_output_property() {
        for outputs in [
            r#"output_properties = ["git.target_worktree"]"#,
            r#"output_properties = [{ name = "git.target_worktree", type = "string" }]"#,
        ] {
            let workflow = parse(&with_outputs(outputs));

            assert_eq!(
                outputs_of(&workflow),
                [("git.target_worktree".to_owned(), OutputType::String, None)],
                "{outputs}"
            );
        }
    }

    fn outputs_of(workflow: &Workflow) -> Vec<(String, OutputType, Option<&str>)> {
        outputs(workflow.step("a").unwrap())
    }

    #[test]
    fn garage_as_a_nested_output_property_name_is_allowed() {
        let workflow = parse(&with_outputs(r#"output_properties = ["a.garage"]"#));

        assert_eq!(
            workflow.step("a").unwrap().output_properties()[0]
                .key()
                .to_string(),
            "a.garage"
        );
    }

    #[test]
    fn rejects_duplicate_output_properties() {
        let found = output_problems(
            r#"output_properties = ["prd_path", { name = "prd_path", type = "number" }]"#,
        );

        assert_eq!(
            found,
            [(
                2,
                OutputPropertyProblem::Duplicate {
                    name: "prd_path".to_owned(),
                    first: 1,
                }
            )]
        );
        assert_eq!(
            found[0].1.to_string(),
            "name 'prd_path' is already declared by output property #1"
        );
    }

    #[test]
    fn rejects_an_output_property_that_is_the_path_of_another() {
        for (outputs, name, other) in [
            (
                r#"output_properties = ["review", "review.has_issues"]"#,
                "review.has_issues",
                "review",
            ),
            (r#"output_properties = ["a.b.c", "a"]"#, "a", "a.b.c"),
        ] {
            let found = output_problems(outputs);

            assert_eq!(
                found,
                [(
                    2,
                    OutputPropertyProblem::Conflict {
                        name: name.to_owned(),
                        other: other.to_owned(),
                        position: 1,
                    }
                )],
                "{outputs}"
            );
        }
        assert!(
            parse(&with_outputs(
                r#"output_properties = ["review.notes", "review.has_issues", "reviewer"]"#
            ))
            .step("a")
            .is_some()
        );
    }

    #[test]
    fn rejects_invalid_output_property_tables() {
        let found = output_problems(
            r#"output_properties = [
    { name = "a", type = "array" },
    { name = "b", format = "x" },
    { type = "boolean" },
    { name = "c", description = 5 },
    { name = 1 },
    { name = "d", type = true },
]"#,
        );

        assert_eq!(
            found,
            [
                (
                    1,
                    OutputPropertyProblem::UnknownType(ParseOutputTypeError::new(
                        "array".to_owned()
                    ))
                ),
                (2, OutputPropertyProblem::UnknownKey("format".to_owned())),
                (3, OutputPropertyProblem::MissingName),
                (4, OutputPropertyProblem::DescriptionNotString("integer")),
                (5, OutputPropertyProblem::NameNotString("integer")),
                (6, OutputPropertyProblem::TypeNotString("boolean")),
            ]
        );
        let messages: Vec<String> = found
            .iter()
            .map(|(_, problem)| problem.to_string())
            .collect();
        assert_eq!(
            messages,
            [
                "invalid type 'array': expected one of string, boolean, number",
                "unknown key 'format', expected name, type or description",
                "name is required",
                "description must be a string, got integer",
                "name must be a string, got integer",
                "type must be a string, got boolean",
            ]
        );
    }

    #[test]
    fn rejects_output_properties_that_are_not_an_array_of_names_or_tables() {
        assert_eq!(
            violations(&with_outputs("output_properties = \"prd_path\"")),
            [Violation::OutputPropertiesNotArray {
                step: at(1, "a"),
                value_type: "string",
            }]
        );
        assert_eq!(
            violations(&with_outputs("output_properties = \"prd_path\""))[0].to_string(),
            "step #1 'a': output_properties must be an array, got string"
        );
        assert_eq!(
            output_problems("output_properties = [1, [\"a\"]]"),
            [
                (1, OutputPropertyProblem::NotNameOrTable("integer")),
                (2, OutputPropertyProblem::NotNameOrTable("array")),
            ]
        );
    }

    #[test]
    fn output_property_violations_are_reported_with_the_others() {
        let source = [
            "[[steps]]\nname = \"a\"\nqueues = [\"\"]\noutput_properties = [\"x\", \"x\"]\ndependencies = [\"y\"]\n\n"
                .to_owned(),
            "[[steps]]\nname = \"b\"\noutput_properties = [\"garage\"]\nclaude.prompt = \"\"\n".to_owned(),
        ]
        .concat();

        assert_eq!(
            violations(&source),
            [
                Violation::UnknownDependency {
                    step: at(1, "a"),
                    dependency: "y".to_owned(),
                },
                Violation::BlankQueue {
                    step: at(1, "a"),
                    position: 1,
                },
                Violation::InvalidOutputProperty {
                    step: at(1, "a"),
                    position: 2,
                    problem: OutputPropertyProblem::Duplicate {
                        name: "x".to_owned(),
                        first: 1,
                    },
                },
                Violation::BlankPrompt(at(2, "b")),
                Violation::InvalidOutputProperty {
                    step: at(2, "b"),
                    position: 1,
                    problem: OutputPropertyProblem::ReservedName("garage".to_owned()),
                },
            ]
        );
    }

    fn with_codex(block: &str) -> String {
        format!("[[steps]]\nname = \"implement\"\n\n[steps.codex]\n{block}\n")
    }

    #[test]
    fn codex_step_with_only_a_prompt_uses_the_default_sandbox_and_no_model_or_effort() {
        let workflow = parse(&with_codex("prompt = \"Implement {{ prd_path }}\""));

        let implement = codex(&workflow.steps()[0]);
        assert_eq!(implement.prompt(), "Implement {{ prd_path }}");
        assert_eq!(implement.model(), None);
        assert_eq!(implement.effort(), None);
        assert_eq!(implement.sandbox().as_str(), "workspace-write");
    }

    #[test]
    fn codex_settings_are_kept_exactly_as_written() {
        let workflow = parse(&with_codex(
            "prompt = \"Hi\"\nmodel = \" M2 \"\neffort = \"minimal\"\nsandbox = \"some-future-mode\"",
        ));

        let implement = codex(&workflow.steps()[0]);
        assert_eq!(implement.model().map(Model::as_str), Some(" M2 "));
        assert_eq!(implement.effort().map(Effort::as_str), Some("minimal"));
        assert_eq!(implement.sandbox().as_str(), "some-future-mode");
    }

    #[test]
    fn free_text_efforts_load_for_both_agent_executors() {
        let workflow = parse(&format!(
            "{}[[steps]]\nname = \"review\"\nclaude.prompt = \"Hi\"\nclaude.effort = \"turbo\"\n",
            with_codex("prompt = \"Hi\"\neffort = \"minimal\"")
        ));

        assert_eq!(
            codex(&workflow.steps()[0]).effort().map(Effort::as_str),
            Some("minimal")
        );
        assert_eq!(claude(&workflow.steps()[1]).effort().as_str(), "turbo");
    }

    #[test]
    fn codex_step_settings_win_over_the_codex_defaults() {
        let workflow = parse(&format!(
            "[properties]\ncodex.model = \"m1\"\ncodex.effort = \"high\"\n\n{}[[steps]]\nname = \"plain\"\ncodex.prompt = \"Hi\"\n",
            with_codex("prompt = \"Hi\"\nmodel = \"m2\"")
        ));

        let implement = codex(&workflow.steps()[0]);
        assert_eq!(implement.model().map(Model::as_str), Some("m2"));
        assert_eq!(implement.effort().map(Effort::as_str), Some("high"));
        let plain = codex(&workflow.steps()[1]);
        assert_eq!(plain.model().map(Model::as_str), Some("m1"));
        assert_eq!(plain.effort().map(Effort::as_str), Some("high"));
    }

    #[test]
    fn rejects_invalid_codex_settings_together() {
        let source = [
            with_codex("prompt = \" \"\nmodel = \"\"\neffort = \" \"\nsandbox = \"  \""),
            "[[steps]]\nname = \"b\"\ndependencies = [\"nowhere\"]\n\n[steps.codex]\nprompt = 1\nmodel = 3\neffort = 2\nsandbox = 1\n\n".to_owned(),
            "[[steps]]\nname = \"c\"\n\n[steps.codex]\nmodel = \"m1\"\n\n".to_owned(),
            "[[steps]]\nname = \"d\"\ncodex.prompt = \"{{ x \"\n\n".to_owned(),
        ]
        .concat();

        let violations = violations(&source);

        assert_eq!(
            violations[..10],
            [
                Violation::BlankPrompt(at(1, "implement")),
                Violation::InvalidModel {
                    step: at(1, "implement"),
                    error: ParseModelError::Blank,
                },
                Violation::InvalidEffort {
                    step: at(1, "implement"),
                    error: ParseEffortError::Blank,
                },
                Violation::InvalidSandbox {
                    step: at(1, "implement"),
                    error: ParseSandboxError::Blank,
                },
                Violation::PromptNotString {
                    step: at(2, "b"),
                    value_type: "integer",
                },
                Violation::ModelNotString {
                    step: at(2, "b"),
                    value_type: "integer",
                },
                Violation::EffortNotString {
                    step: at(2, "b"),
                    value_type: "integer",
                },
                Violation::SandboxNotString {
                    step: at(2, "b"),
                    value_type: "integer",
                },
                Violation::UnknownDependency {
                    step: at(2, "b"),
                    dependency: "nowhere".to_owned(),
                },
                Violation::MissingPrompt(at(3, "c")),
            ]
        );
        assert!(
            matches!(&violations[10], Violation::InvalidTemplate { step, .. } if *step == at(4, "d")),
            "{violations:?}"
        );
        assert_eq!(violations.len(), 11, "{violations:?}");
        let messages: Vec<String> = violations.iter().map(ToString::to_string).collect();
        assert_eq!(
            messages[..4],
            [
                "step #1 'implement': prompt must contain a non-whitespace character",
                "step #1 'implement': model must contain a non-whitespace character",
                "step #1 'implement': effort must contain a non-whitespace character",
                "step #1 'implement': sandbox must contain a non-whitespace character",
            ]
        );
        assert_eq!(
            messages[5],
            "step #2 'b': model must be a string, got integer"
        );
        assert_eq!(
            messages[7],
            "step #2 'b': sandbox must be a string, got integer"
        );
        assert_eq!(
            messages[9],
            "step #3 'c': prompt is required in [steps.codex]"
        );
    }

    #[test]
    fn rejects_steps_named_after_an_executor() {
        for name in ["claude", "codex"] {
            let violations = violations(&format!(
                "{}[[steps]]\nname = \"other\"\ndependencies = [\"{name}\"]\n",
                step(name, "Hi")
            ));

            assert_eq!(
                violations,
                [Violation::ReservedName { step: at(1, name) }],
                "{name}"
            );
            assert_eq!(
                violations[0].to_string(),
                format!(
                    "step #1 '{name}': name '{name}' is reserved for the settings of the claude and codex executors"
                )
            );
        }
        assert_eq!(
            parse(&[step("Claude", "Hi"), step("codex_review", "Hi")].concat())
                .steps()
                .len(),
            2
        );
    }

    #[test]
    fn codex_steps_take_queues_hooks_conditions_and_output_properties() {
        let workflow = parse(&format!(
            "{}{}",
            step("review", "Hi"),
            "[[steps]]\nname = \"fix\"\ndependencies = [\"review\"]\nqueues = [\"{{ repo }}-code\"]\nbefore = [\"review\"]\nwhen = [\"review_done == 'true'\"]\nafter = [\"review\"]\noutput_properties = [\"commit_sha\"]\ncodex.prompt = \"Fix\"\n"
        ));

        let fix = workflow.step("fix").unwrap();
        assert_eq!(fix.dependencies(), ["review"]);
        assert_eq!(fix.queues(), ["{{ repo }}-code"]);
        assert_eq!(fix.before(), ["review"]);
        assert_eq!(fix.when(), ["review_done == 'true'"]);
        assert_eq!(fix.after(), ["review"]);
        assert_eq!(fix.output_properties()[0].key().to_string(), "commit_sha");
        assert_eq!(codex(fix).prompt(), "Fix");
    }

    #[test]
    fn output_properties_may_return_executor_settings_as_strings() {
        let workflow = parse(&with_outputs(
            "output_properties = [\"codex.model\", \"claude.effort\", { name = \"claude.model\", type = \"string\" }]",
        ));

        let names: Vec<String> = workflow.steps()[0]
            .output_properties()
            .iter()
            .map(|property| property.key().to_string())
            .collect();
        assert_eq!(names, ["codex.model", "claude.effort", "claude.model"]);
    }

    #[test]
    fn rejects_output_properties_that_cannot_hold_executor_settings() {
        for (outputs, message) in [
            (
                "output_properties = [{ name = \"codex.model\", type = \"boolean\" }]",
                "step #1 'a': output property #1: 'codex.model' must have type 'string', got 'boolean'",
            ),
            (
                "output_properties = [\"model\"]",
                "step #1 'a': output property #1: 'model' is no longer supported, use 'claude.model'",
            ),
            (
                "output_properties = [\"effort.x\"]",
                "step #1 'a': output property #1: 'effort' is no longer supported, use 'claude.effort'",
            ),
            (
                "output_properties = [\"claude\"]",
                "step #1 'a': output property #1: invalid 'claude': 'claude' may hold only 'model' and 'effort'",
            ),
            (
                "output_properties = [\"x\", \"codex.sandbox\"]",
                "step #1 'a': output property #2: invalid 'codex.sandbox': 'codex' may hold only 'model' and 'effort'",
            ),
        ] {
            let violations = violations(&with_outputs(outputs));

            assert_eq!(violations.len(), 1, "{outputs}: {violations:?}");
            assert_eq!(violations[0].to_string(), message, "{outputs}");
        }
    }
}
