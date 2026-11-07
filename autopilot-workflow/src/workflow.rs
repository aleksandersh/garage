use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use autopilot_common::{Effort, Model, ParseEffortError, ParseModelError};
use minijinja::Environment;
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workflow {
    steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    name: String,
    prompt: String,
    model: Model,
    effort: Effort,
    on_complete: Option<String>,
    dependencies: Vec<String>,
}

impl Step {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    pub fn model(&self) -> Model {
        self.model
    }

    pub fn effort(&self) -> Effort {
        self.effort
    }

    pub fn on_complete(&self) -> Option<&str> {
        self.on_complete.as_deref()
    }

    pub fn dependencies(&self) -> &[String] {
        &self.dependencies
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
    #[error("{0}: prompt must contain a non-whitespace character")]
    BlankPrompt(StepRef),
    #[error("{step}: prompt has invalid template syntax: {message}")]
    InvalidTemplate { step: StepRef, message: String },
    #[error("{step}: {error}")]
    UnknownModel {
        step: StepRef,
        error: ParseModelError,
    },
    #[error("{step}: {error}")]
    UnknownEffort {
        step: StepRef,
        error: ParseEffortError,
    },
    #[error("{step}: on_complete '{target}' does not match any step name")]
    UnknownOnComplete { step: StepRef, target: String },
    #[error("{step}: dependency '{dependency}' does not match any step name")]
    UnknownDependency { step: StepRef, dependency: String },
    #[error("on_complete links form a cycle: {}", cycle_path(.0))]
    Cycle(Vec<String>),
    #[error("dependencies form a cycle: {}", cycle_path(.0))]
    DependencyCycle(Vec<String>),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkflowFile {
    #[serde(default)]
    steps: Vec<StepEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StepEntry {
    name: String,
    prompt: String,
    model: Option<String>,
    effort: Option<String>,
    on_complete: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
}

impl Workflow {
    pub fn load(path: impl AsRef<Path>) -> Result<Workflow, WorkflowError> {
        let path = path.as_ref();
        let source = fs::read_to_string(path).map_err(|source| WorkflowError::Read {
            path: path.to_owned(),
            source,
        })?;
        let file: WorkflowFile =
            toml::from_str(&source).map_err(|source| WorkflowError::Parse {
                path: path.to_owned(),
                source,
            })?;
        validate(&file.steps).map_err(|violations| WorkflowError::Invalid {
            path: path.to_owned(),
            violations,
        })
    }

    pub fn from_toml_str(source: &str) -> Result<Workflow, WorkflowError> {
        let path = PathBuf::from("<string>");
        let file: WorkflowFile = toml::from_str(source).map_err(|source| WorkflowError::Parse {
            path: path.clone(),
            source,
        })?;
        validate(&file.steps).map_err(|violations| WorkflowError::Invalid { path, violations })
    }

    pub fn steps(&self) -> &[Step] {
        &self.steps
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

fn validate(entries: &[StepEntry]) -> Result<Workflow, Vec<Violation>> {
    if entries.is_empty() {
        return Err(vec![Violation::NoSteps]);
    }
    let first_by_name = first_index_by_name(entries);
    let mut violations = Vec::new();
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
        if is_blank(&entry.prompt) {
            violations.push(Violation::BlankPrompt(step.clone()));
        } else if let Err(err) = Environment::new().template_from_str(&entry.prompt) {
            violations.push(Violation::InvalidTemplate {
                step: step.clone(),
                message: template_error_message(&err),
            });
        }
        let model = parse_or_default(entry.model.as_deref()).unwrap_or_else(|error| {
            violations.push(Violation::UnknownModel {
                step: step.clone(),
                error,
            });
            Model::default()
        });
        let effort = parse_or_default(entry.effort.as_deref()).unwrap_or_else(|error| {
            violations.push(Violation::UnknownEffort {
                step: step.clone(),
                error,
            });
            Effort::default()
        });
        if let Some(target) = &entry.on_complete
            && !first_by_name.contains_key(target.as_str())
        {
            violations.push(Violation::UnknownOnComplete {
                step: step.clone(),
                target: target.clone(),
            });
        }
        for dependency in &entry.dependencies {
            if !first_by_name.contains_key(dependency.as_str()) {
                violations.push(Violation::UnknownDependency {
                    step: step.clone(),
                    dependency: dependency.clone(),
                });
            }
        }
        steps.push(Step {
            name: entry.name.clone(),
            prompt: entry.prompt.clone(),
            model,
            effort,
            on_complete: entry.on_complete.clone(),
            dependencies: entry.dependencies.clone(),
        });
    }
    violations.extend(
        find_cycles(entries, &first_by_name)
            .into_iter()
            .map(Violation::Cycle),
    );
    violations.extend(
        find_dependency_cycles(entries, &first_by_name)
            .into_iter()
            .map(Violation::DependencyCycle),
    );
    if violations.is_empty() {
        Ok(Workflow { steps })
    } else {
        Err(violations)
    }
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

fn find_cycles(entries: &[StepEntry], first_by_name: &HashMap<&str, usize>) -> Vec<Vec<String>> {
    let next: Vec<Option<usize>> = entries
        .iter()
        .map(|entry| {
            entry
                .on_complete
                .as_deref()
                .and_then(|target| first_by_name.get(target).copied())
        })
        .collect();
    let mut visited = vec![false; entries.len()];
    let mut cycles = Vec::new();
    for start in 0..entries.len() {
        let mut path = Vec::new();
        let mut current = Some(start);
        while let Some(index) = current
            && !visited[index]
        {
            visited[index] = true;
            path.push(index);
            current = next[index];
        }
        if let Some(index) = current
            && let Some(cycle_start) = path.iter().position(|&step| step == index)
        {
            cycles.push(
                path[cycle_start..]
                    .iter()
                    .map(|&step| entries[step].name.clone())
                    .collect(),
            );
        }
    }
    cycles
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Color {
    White,
    Gray,
    Black,
}

fn find_dependency_cycles(
    entries: &[StepEntry],
    first_by_name: &HashMap<&str, usize>,
) -> Vec<Vec<String>> {
    let mut color = vec![Color::White; entries.len()];
    let mut cycles = Vec::new();
    for start in 0..entries.len() {
        if color[start] == Color::White {
            let mut path = Vec::new();
            dfs_dependencies(
                entries,
                first_by_name,
                start,
                &mut color,
                &mut path,
                &mut cycles,
            );
        }
    }
    cycles
}

fn dfs_dependencies(
    entries: &[StepEntry],
    first_by_name: &HashMap<&str, usize>,
    node: usize,
    color: &mut [Color],
    path: &mut Vec<usize>,
    cycles: &mut Vec<Vec<String>>,
) {
    color[node] = Color::Gray;
    path.push(node);
    for dep_name in &entries[node].dependencies {
        if let Some(&dep_index) = first_by_name.get(dep_name.as_str()) {
            match color[dep_index] {
                Color::White => {
                    dfs_dependencies(entries, first_by_name, dep_index, color, path, cycles);
                }
                Color::Gray => {
                    if let Some(cycle_start) = path.iter().position(|&i| i == dep_index) {
                        cycles.push(
                            path[cycle_start..]
                                .iter()
                                .map(|&i| entries[i].name.clone())
                                .collect(),
                        );
                    }
                }
                Color::Black => {}
            }
        }
    }
    path.pop();
    color[node] = Color::Black;
}

fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

fn parse_or_default<T: FromStr + Default>(value: Option<&str>) -> Result<T, T::Err> {
    value.map_or_else(|| Ok(T::default()), str::parse)
}

fn template_error_message(err: &minijinja::Error) -> String {
    let detail = err
        .detail()
        .map_or_else(|| err.kind().to_string(), str::to_owned);
    match err.line() {
        Some(line) => format!("{detail} (prompt line {line})"),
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

    use tempfile::TempDir;

    use super::*;

    type Links<'a> = &'a [(&'a str, Option<&'a str>)];

    const EXAMPLE: &str = r#"
[[steps]]
name = "greeting"
prompt = "My name is {{ user_name }}. What is yours?"
model = "claude-opus-4-6"
effort = "xhigh"
on_complete = "farewell"

[[steps]]
name = "farewell"
prompt = "OK, bye!"
"#;

    const PIPELINE: &str = r#"
[[steps]]
name = "create_worktree"
prompt = "create git worktree {{ feature_name }}"

[[steps]]
name = "checkout_branch"
prompt = "checkout git branch {{ feature_name }}"

[[steps]]
name = "write_prd"
prompt = "/prd {{ prd_file }}"
dependencies = ["create_worktree", "checkout_branch"]

[[steps]]
name = "setup_environment"
prompt = "run init.sh script to set up environment."

[[steps]]
name = "write_code"
prompt = "Implement {{ prd_file }} PRD."
dependencies = ["write_prd", "setup_environment"]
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

    fn step(name: &str, prompt: &str, on_complete: Option<&str>) -> String {
        let on_complete = on_complete
            .map(|target| format!("on_complete = \"{target}\"\n"))
            .unwrap_or_default();
        format!("[[steps]]\nname = \"{name}\"\nprompt = \"{prompt}\"\n{on_complete}\n")
    }

    fn steps(links: Links) -> String {
        links
            .iter()
            .map(|&(name, on_complete)| step(name, "Hi", on_complete))
            .collect()
    }

    fn with_dependencies(name: &str, dependencies: &[&str]) -> String {
        let dependencies = dependencies
            .iter()
            .map(|dependency| format!("\"{dependency}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "[[steps]]\nname = \"{name}\"\nprompt = \"Hi\"\ndependencies = [{dependencies}]\n\n"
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
            greeting.prompt(),
            "My name is {{ user_name }}. What is yours?"
        );
        assert_eq!(greeting.model(), Model::ClaudeOpus4_6);
        assert_eq!(greeting.effort(), Effort::Xhigh);
        assert_eq!(greeting.on_complete(), Some("farewell"));
        assert_eq!(greeting.dependencies(), [] as [String; 0]);

        let farewell = &workflow.steps()[1];
        assert_eq!(farewell.name(), "farewell");
        assert_eq!(farewell.prompt(), "OK, bye!");
        assert_eq!(farewell.on_complete(), None);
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
            "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\nmodel = \"claude-sonnet-5-5\"\neffort = \"low\"\n",
        );

        assert_eq!(workflow.steps()[0].model(), Model::ClaudeSonnet5_5);
        assert_eq!(workflow.steps()[0].effort(), Effort::Low);
    }

    #[test]
    fn accepts_every_known_model_and_effort() {
        for model in Model::ALL {
            for effort in Effort::ALL {
                let workflow = parse(&format!(
                    "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\nmodel = \"{model}\"\neffort = \"{effort}\"\n"
                ));

                assert_eq!(workflow.steps()[0].model(), model);
                assert_eq!(workflow.steps()[0].effort(), effort);
            }
        }
    }

    #[test]
    fn keeps_multi_line_prompt_byte_for_byte() {
        let workflow = parse(
            "[[steps]]\nname = \"a\"\nprompt = \"\"\"\n  First line\n\tSecond {{ x }}\n\n  \"\"\"\n",
        );

        assert_eq!(
            workflow.steps()[0].prompt(),
            "  First line\n\tSecond {{ x }}\n\n  "
        );
    }

    #[test]
    fn accepts_valid_link_shapes() {
        let cases: [Links; 3] = [
            &[("a", Some("c")), ("b", Some("c")), ("c", None)],
            &[("a", Some("b")), ("b", Some("c")), ("c", None)],
            &[("a", None), ("unreachable", None)],
        ];

        for links in cases {
            let workflow = parse(&steps(links));

            let names: Vec<&str> = workflow.steps().iter().map(Step::name).collect();
            let expected: Vec<&str> = links.iter().map(|&(name, _)| name).collect();
            assert_eq!(names, expected);
        }
    }

    #[test]
    fn does_not_render_templates() {
        let workflow = parse(&step("a", "Hi {{ anything }}", None));

        assert_eq!(workflow.steps()[0].prompt(), "Hi {{ anything }}");
    }

    #[test]
    fn step_names_are_case_sensitive() {
        let workflow = parse(&steps(&[("Greeting", None), ("greeting", None)]));

        assert_eq!(workflow.steps().len(), 2);
    }

    #[test]
    fn rejects_duplicate_names() {
        let violations = violations(&steps(&[("greeting", None), ("greeting", None)]));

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
            let violations = violations(&step(name, "Hi", None));

            assert_eq!(violations, [Violation::BlankName(at(1, name))]);
            assert!(violations[0].to_string().contains("name"), "{name:?}");
        }
    }

    #[test]
    fn rejects_unknown_models() {
        for model in ["gpt-4", "opus", "CLAUDE-OPUS-4-6"] {
            let violations = violations(&format!(
                "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\nmodel = \"{model}\"\n"
            ));

            assert_eq!(
                violations,
                [Violation::UnknownModel {
                    step: at(1, "a"),
                    error: ParseModelError(model.to_owned()),
                }]
            );
            let message = violations[0].to_string();
            assert!(message.contains("step #1 'a'"), "{message}");
            assert!(message.contains(model), "{message}");
            for known in Model::ALL {
                assert!(message.contains(known.as_str()), "{message}");
            }
        }
    }

    #[test]
    fn rejects_unknown_efforts() {
        for effort in ["extreme", "HIGH"] {
            let violations = violations(&format!(
                "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\neffort = \"{effort}\"\n"
            ));

            assert_eq!(
                violations,
                [Violation::UnknownEffort {
                    step: at(1, "a"),
                    error: ParseEffortError(effort.to_owned()),
                }]
            );
            assert!(
                violations[0]
                    .to_string()
                    .contains("low, medium, high, xhigh, max")
            );
        }
    }

    #[test]
    fn rejects_blank_prompts() {
        for prompt in ["", "  \\n\\t "] {
            let violations = violations(&step("a", prompt, None));

            assert_eq!(violations, [Violation::BlankPrompt(at(1, "a"))]);
            assert!(violations[0].to_string().contains("step #1 'a'"));
        }
    }

    #[test]
    fn rejects_invalid_template_syntax() {
        let violations = violations(&step("a", "Hello {{ user_name", None));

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
    fn rejects_unknown_on_complete() {
        for target in ["missing", ""] {
            let violations = violations(&step("a", "Hi", Some(target)));

            assert_eq!(
                violations,
                [Violation::UnknownOnComplete {
                    step: at(1, "a"),
                    target: target.to_owned(),
                }]
            );
        }
        assert_eq!(
            violations(&step("a", "Hi", Some("missing")))[0].to_string(),
            "step #1 'a': on_complete 'missing' does not match any step name"
        );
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
    fn rejects_cycles_in_link_order() {
        let cases: [(Links, &[&str], &str); 3] = [
            (&[("a", Some("a"))], &["a"], "'a' -> 'a'"),
            (
                &[("a", Some("b")), ("b", Some("a"))],
                &["a", "b"],
                "'a' -> 'b' -> 'a'",
            ),
            (
                &[
                    ("x", Some("b")),
                    ("a", Some("b")),
                    ("b", Some("c")),
                    ("c", Some("b")),
                ],
                &["b", "c"],
                "'b' -> 'c' -> 'b'",
            ),
        ];

        for (links, cycle, path) in cases {
            let violations = violations(&steps(links));

            let expected = cycle.iter().map(|&name| name.to_owned()).collect();
            assert_eq!(violations, [Violation::Cycle(expected)]);
            assert_eq!(
                violations[0].to_string(),
                format!("on_complete links form a cycle: {path}")
            );
        }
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
                "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\non_compete = \"b\"\n",
                "on_compete",
            ),
            (
                "version = 1\n[[steps]]\nname = \"a\"\nprompt = \"Hi\"\n",
                "version",
            ),
            ("[[steps]]\nname = \"a\"\nprompt = 5\n", "invalid type"),
            ("[[steps]]\nprompt = \"Hi\"\n", "name"),
            ("[[steps]]\nname = \"a\"\n", "prompt"),
            (
                "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\nmodel = 4\n",
                "invalid type",
            ),
            (
                "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\neffort = true\n",
                "invalid type",
            ),
            (
                "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\non_complete = [\"b\"]\n",
                "invalid type",
            ),
            (
                "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\ndependencies = \"a\"\n",
                "invalid type",
            ),
            (
                "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\ndependencies = [1]\n",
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
        assert!(parse_error("[[steps]]\nprompt = \"Hi\"\n").contains("missing field `name`"));
        assert!(parse_error("[[steps]]\nname = \"a\"\n").contains("missing field `prompt`"));
    }

    #[test]
    fn reports_line_of_invalid_toml() {
        let message = parse_error("[[steps]]\nname = \"a\"\nprompt = \"Hi\n");

        assert!(message.contains("line 3"), "{message}");
    }

    #[test]
    fn reports_all_violations_together() {
        let source = [
            step("greeting", "Hi", None),
            step("greeting", "Hi again", None),
            "[[steps]]\nname = \"work\"\nprompt = \"Do it\"\neffort = \"extreme\"\ndependencies = [\"nowhere\"]\n\n".to_owned(),
            step("done", "Bye", Some("missing")),
        ]
        .concat();

        assert_eq!(
            violations(&source),
            [
                Violation::DuplicateName {
                    step: at(2, "greeting"),
                    first: 1,
                },
                Violation::UnknownEffort {
                    step: at(3, "work"),
                    error: ParseEffortError("extreme".to_owned()),
                },
                Violation::UnknownDependency {
                    step: at(3, "work"),
                    dependency: "nowhere".to_owned(),
                },
                Violation::UnknownOnComplete {
                    step: at(4, "done"),
                    target: "missing".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn invalid_error_lists_one_violation_per_line() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bad.toml");
        fs::write(&path, steps(&[("a", Some("a")), ("a", None)])).unwrap();

        let message = Workflow::load(&path).unwrap_err().to_string();

        assert_eq!(
            message,
            format!(
                "workflow file '{}' is invalid:\n  step #2 'a': duplicate name 'a', already used by step #1\n  on_complete links form a cycle: 'a' -> 'a'",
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
}
