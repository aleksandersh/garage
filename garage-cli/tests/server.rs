mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use chrono::{TimeDelta, Utc};
use garage_common::{NewTask, StorageConfig, Task, TaskProperty, TaskStatus, TaskUpdate};
use serde_json::{Value, json};
use support::{
    ESC, EXAMPLE, Fixture, Server, assert_postponed, fails, is_running, sqlite_url, stderr, stdout,
    strip_ansi, strip_timestamps, succeeds, wait_until,
};
use tempfile::TempDir;

const WAIT_FOR_SIGNAL: &str = r#"trap 'exit 130' INT; touch "$dir/ready"; exec sleep 30"#;
const WAIT_FOR_RELEASE: &str =
    r#"touch "$dir/ready"; while [ ! -e "$dir/release" ]; do sleep 0.05; done"#;
const GREETING: &str = "My name is Alex. What is yours?";
const FAREWELL: &str = "OK, bye!";
const HINT: &str = "Press Esc twice to exit";
const WAITING: &str = "Waiting for the running tasks to finish and exit";
const PIPELINE: &str = r#"[[steps]]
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
const PIPELINE_STEPS: [&str; 5] = [
    "create_worktree",
    "checkout_branch",
    "write_prd",
    "setup_environment",
    "write_code",
];
const CREATE_WORKTREE: &str = "create git worktree feat-x";
const CHECKOUT_BRANCH: &str = "checkout git branch feat-x";
const WRITE_PRD: &str = "/prd prd/feat-x.md";
const SETUP_ENVIRONMENT: &str = "run init.sh script to set up environment.";
const WRITE_CODE: &str = "Implement prd/feat-x.md PRD.";

const DEFAULT_ARGS: &str = "-p --model claude-opus-5-5 --effort xhigh --permission-mode auto --output-format stream-json --verbose";

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Option<Value> properties signature used by Fixture::task"
)]
fn alex() -> Option<Value> {
    Some(json!({"user_name": "Alex"}))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Option<Value> properties signature used by Fixture::task"
)]
fn feature() -> Option<Value> {
    Some(json!({"feature_name": "feat-x", "prd_file": "prd/feat-x.md"}))
}

fn step(name: &str, prompt: &str) -> String {
    format!("[[steps]]\nname = \"{name}\"\nclaude.prompt = \"{prompt}\"\n\n")
}

#[tokio::test]
async fn prints_usage() {
    let f = Fixture::new("").await;

    let output = f.run(&["--help"]).await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stdout = stdout(&output);
    for expected in [
        "Usage: garage run",
        "--workflow",
        "[default: garage_workflow.toml]",
    ] {
        assert!(stdout.contains(expected), "{expected}: {stdout}");
    }
}

#[tokio::test]
async fn usage_errors_exit_with_2_without_running_tasks() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;

    let stderr_text = fails(&f.run(&["--unknown"]).await, 2);
    assert!(stderr_text.contains("--unknown"), "{stderr_text}");

    assert!(!f.started());
    assert_eq!(f.get(task.id).await, task);
}

#[tokio::test]
async fn invalid_runner_env_exits_with_1_without_running_tasks() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let cases: [(&str, &str, &str); 6] = [
        ("GARAGE_RUNNER_INTERVAL", "0", "GARAGE_RUNNER_INTERVAL"),
        ("GARAGE_RUNNER_INTERVAL", "-5", "GARAGE_RUNNER_INTERVAL"),
        ("GARAGE_RUNNER_INTERVAL", "abc", "GARAGE_RUNNER_INTERVAL"),
        ("GARAGE_RUNNER_INTERVAL", "1.5", "GARAGE_RUNNER_INTERVAL"),
        (
            "GARAGE_RUNNER_CONCURRENCY",
            "0",
            "GARAGE_RUNNER_CONCURRENCY",
        ),
        (
            "GARAGE_RUNNER_CONCURRENCY",
            "abc",
            "GARAGE_RUNNER_CONCURRENCY",
        ),
    ];

    for (var, value, expected) in cases {
        let output = Server::start(f.command().arg("run").env(var, value))
            .finish()
            .await;

        let stderr_text = fails(&output, 1);
        assert!(
            stderr_text.contains(expected),
            "{var}={value}: {stderr_text}"
        );
    }
    assert!(!f.started());
    assert_eq!(f.get(task.id).await, task);
}

#[tokio::test]
async fn invalid_workflow_exits_with_1_without_opening_storage() {
    let f = Fixture::new("").await;
    let task = f.task(Some("greeting"), alex()).await;
    f.write(
        "undefined.toml",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Code\"\ndependencies = [\"undefined_step\"]\n",
    );
    f.write(
        "blank_model.toml",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Code\"\nclaude.model = \"   \"\n",
    );
    f.write(
        "number_model.toml",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Code\"\nclaude.model = 4\n",
    );
    f.write(
        "unknown_effort.toml",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Code\"\nclaude.effort = \"extreme\"\n",
    );
    f.write(
        "old_schema.toml",
        "[[steps]]\nname = \"code\"\nprompt = \"Code\"\n",
    );
    f.write(
        "both_executors.toml",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Code\"\ncmd.cmd = \"echo\"\n\n[[steps]]\nname = \"check\"\ncmd.cmd = \"  \"\n",
    );
    let unopened = f.path("unopened.db");
    let cases = [
        (
            "old_schema.toml",
            "error: cannot parse workflow file 'old_schema.toml': TOML parse error at line 3",
        ),
        (
            "both_executors.toml",
            "error: workflow file 'both_executors.toml' is invalid:\n  step #1 'code': step has both [steps.claude] and [steps.cmd]; a step has at most one executor\n  step #2 'check': cmd must contain a non-whitespace character\n",
        ),
        (
            "blank_model.toml",
            "error: workflow file 'blank_model.toml' is invalid:\n  step #1 'code': model must contain a non-whitespace character\n",
        ),
        (
            "number_model.toml",
            "error: cannot parse workflow file 'number_model.toml'",
        ),
        (
            "unknown_effort.toml",
            "error: workflow file 'unknown_effort.toml' is invalid:\n  step #1 'code': invalid effort 'extreme': expected one of low, medium, high, xhigh, max\n",
        ),
        (
            "missing.toml",
            "error: cannot read workflow file 'missing.toml': No such file or directory",
        ),
        (
            "undefined.toml",
            "error: workflow file 'undefined.toml' is invalid:\n  step #1 'code': dependency 'undefined_step' does not match any step name\n",
        ),
    ];

    for (workflow, expected) in cases {
        let default_db = f.run(&["--workflow", workflow]).await;
        let other_db = Server::start(
            f.command()
                .arg("run")
                .args(["--workflow", workflow])
                .env(StorageConfig::URL_VAR, sqlite_url(&unopened)),
        )
        .finish()
        .await;

        for output in [default_db, other_db] {
            let stderr = fails(&output, 1);
            assert!(stderr.starts_with(expected), "{stderr}");
        }
    }
    assert!(!unopened.exists());
    assert!(!f.started());
    assert_eq!(f.get(task.id).await, task);
}

#[tokio::test]
async fn invalid_max_connections_exits_with_1() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;

    for value in ["0", "-1", "abc", ""] {
        let output = Server::start(
            f.command()
                .arg("run")
                .env("GARAGE_RUNNER_INTERVAL", "1")
                .env(StorageConfig::MAX_CONNECTIONS_VAR, value),
        )
        .finish()
        .await;

        let stderr = fails(&output, 1);
        assert!(
            stderr.contains(StorageConfig::MAX_CONNECTIONS_VAR),
            "{value:?}: {stderr}"
        );
    }
    assert!(!f.started());
    assert_eq!(f.get(task.id).await, task);
}

#[tokio::test]
async fn unopenable_database_exits_with_1() {
    let f = Fixture::new("").await;
    let url = sqlite_url(&f.path("missing").join("x.db"));

    let output = Server::start(
        f.command()
            .arg("run")
            .env("GARAGE_RUNNER_INTERVAL", "1")
            .env(StorageConfig::URL_VAR, &url),
    )
    .finish()
    .await;

    let stderr = fails(&output, 1);
    assert!(stderr.contains(&url), "{stderr}");
}

#[tokio::test]
async fn runs_with_default_workflow_and_database_in_working_directory() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn(&[]);

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert_eq!(f.prompts(), [FAREWELL]);
}

#[tokio::test]
async fn uses_database_url_from_environment() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let elsewhere = f.path("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("garage_workflow.toml"), EXAMPLE).unwrap();
    let server = Server::start(
        f.command()
            .current_dir(&elsewhere)
            .arg("run")
            .env("GARAGE_RUNNER_INTERVAL", "1")
            .env(StorageConfig::URL_VAR, sqlite_url(&f.path("garage.db"))),
    );

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert!(!elsewhere.join("garage.db").exists());
}

#[tokio::test]
async fn accepts_flags_with_and_without_equals_sign() {
    let f = Fixture::new("").await;
    let workflow = f.write("flows/custom.toml", &step("custom", "Custom"));
    let absolute = workflow.to_str().unwrap();
    let cases: [&[&str]; 2] = [
        &["--workflow", "flows/custom.toml"],
        &[&format!("--workflow={absolute}")],
    ];

    for args in cases {
        let task = f.task(Some("custom"), None).await;
        let server = f.spawn_with_interval(1, args);

        f.wait_for(task.id, TaskStatus::Finished, "custom").await;

        server.stop().await;
    }
    assert_eq!(f.prompts(), ["Custom", "Custom"]);
}

#[tokio::test]
async fn runs_task_through_every_step_until_finished() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\n",
        "claude.prompt = \"My name is {{ user_name }}. What is yours?\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"OK, bye!\"\n",
        "dependencies = [\"greeting\"]\n",
    ));
    let task = f
        .add_task(NewTask {
            project_id: f.project_id,
            name: Some("Say hi".to_owned()),
            target_step: Some("farewell".to_owned()),
            status: Some(TaskStatus::Active),
            properties: alex(),
        })
        .await;
    let server = f.spawn_with_interval(60, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert_eq!(f.runs(), [DEFAULT_ARGS, DEFAULT_ARGS]);
    assert_eq!(f.prompts(), [GREETING, FAREWELL]);
    assert_eq!(f.cwds(), [f.work_dir(), f.work_dir()]);
    assert_eq!(finished.name, task.name);
    assert_eq!(finished.project_id, task.project_id);
    assert_eq!(finished.properties, task.properties);
}

#[tokio::test]
async fn passes_model_and_effort_of_step() {
    let f = Fixture::new("").await;
    f.workflow(
        "[[steps]]\nname = \"review\"\nclaude.prompt = \"Review it\"\nclaude.model = \"claude-sonnet-5-5\"\nclaude.effort = \"low\"\n",
    );
    let task = f.task(Some("review"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "review").await;

    server.stop().await;
    assert_eq!(
        f.runs(),
        [
            "-p --model claude-sonnet-5-5 --effort low --permission-mode auto --output-format stream-json --verbose"
        ]
    );
    assert_eq!(f.prompts(), ["Review it"]);
}

#[tokio::test]
async fn passes_any_model_of_step_to_claude_unchanged() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"future\"\nclaude.prompt = \"Future\"\nclaude.model = \"claude-opus-6-0\"\n\n",
        "[[steps]]\nname = \"alias\"\nclaude.prompt = \"Alias\"\nclaude.model = \"opus\"\n",
        "dependencies = [\"future\"]\n\n",
        "[[steps]]\nname = \"upper\"\nclaude.prompt = \"Upper\"\nclaude.model = \"CLAUDE-OPUS-4-6\"\n",
        "dependencies = [\"alias\"]\n\n",
        "[[steps]]\nname = \"plain\"\nclaude.prompt = \"Plain\"\ndependencies = [\"upper\"]\n",
    ));
    let task = f.task(Some("plain"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "plain").await;

    server.stop().await;
    assert_eq!(
        f.runs(),
        [
            "-p --model claude-opus-6-0 --effort xhigh --permission-mode auto --output-format stream-json --verbose",
            "-p --model opus --effort xhigh --permission-mode auto --output-format stream-json --verbose",
            "-p --model CLAUDE-OPUS-4-6 --effort xhigh --permission-mode auto --output-format stream-json --verbose",
            DEFAULT_ARGS,
        ]
    );
    assert_eq!(f.prompts(), ["Future", "Alias", "Upper", "Plain"]);
}

#[tokio::test]
async fn model_overrides_unknown_to_garage_are_passed_to_claude() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"prd\"\nclaude.prompt = \"Write PRD\"\nclaude.model = \"claude-opus-4-6\"\n\n",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Write code\"\ndependencies = [\"prd\"]\n",
    ));
    let task_wide = f
        .task(Some("code"), Some(json!({"model": "claude-opus-6-0"})))
        .await;
    let step_only = f
        .task(
            Some("code"),
            Some(json!({"prd": {"model": "my-custom-model"}})),
        )
        .await;
    let both = f
        .task(
            Some("code"),
            Some(json!({"model": "claude-opus-6-0", "prd": {"model": "my-custom-model"}})),
        )
        .await;
    let server = f.spawn_with_concurrency(1, 1, &[]);

    for task in [&task_wide, &step_only, &both] {
        let finished = f.wait_for(task.id, TaskStatus::Finished, "code").await;
        assert_eq!(finished.properties, task.properties);
    }

    server.stop().await;
    assert_eq!(
        f.runs(),
        [
            "-p --model claude-opus-6-0 --effort xhigh --permission-mode auto --output-format stream-json --verbose",
            "-p --model claude-opus-6-0 --effort xhigh --permission-mode auto --output-format stream-json --verbose",
            "-p --model my-custom-model --effort xhigh --permission-mode auto --output-format stream-json --verbose",
            DEFAULT_ARGS,
            "-p --model my-custom-model --effort xhigh --permission-mode auto --output-format stream-json --verbose",
            "-p --model claude-opus-6-0 --effort xhigh --permission-mode auto --output-format stream-json --verbose",
        ]
    );
}

#[tokio::test]
async fn model_rejected_by_claude_fails_the_step() {
    let f = Fixture::new(r#"case "$*" in *"--model claude-opus-9-9 "*) exit 1;; esac"#).await;
    f.workflow(concat!(
        "[[steps]]\nname = \"prd\"\nclaude.prompt = \"Write PRD\"\nclaude.model = \"claude-opus-9-9\"\n\n",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Write code\"\ndependencies = [\"prd\"]\n",
    ));
    let task = f.task(Some("code"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let cancelled = f.wait_for(task.id, TaskStatus::Cancelled, "code").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("task 1: step 'prd' finished: exit code 1"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: finished, now CANCELLED: step 'prd' failed"),
        "{stderr}"
    );
    assert_eq!(
        f.runs(),
        [
            "-p --model claude-opus-9-9 --effort xhigh --permission-mode auto --output-format stream-json --verbose"
        ]
    );
    assert_eq!(cancelled.passed_steps, Vec::<String>::new());
}

#[tokio::test]
async fn task_wide_overrides_replace_model_and_effort_of_every_step() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\n",
        "claude.prompt = \"My name is {{ user_name }}. What is yours?\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"OK, bye!\"\n",
        "dependencies = [\"greeting\"]\n",
    ));
    let task = f
        .task(
            Some("farewell"),
            Some(json!({"user_name": "Alex", "model": "claude-fable-5-1", "effort": "medium"})),
        )
        .await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    let fable_medium = "-p --model claude-fable-5-1 --effort medium --permission-mode auto --output-format stream-json --verbose";
    assert_eq!(f.runs(), [fable_medium, fable_medium]);
    assert_eq!(f.prompts(), [GREETING, FAREWELL]);
    assert_eq!(finished.properties, task.properties);
}

#[tokio::test]
async fn step_overrides_apply_to_their_step_before_task_wide_overrides() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"prd\"\nclaude.prompt = \"Write PRD\"\nclaude.model = \"claude-opus-4-6\"\n",
        "claude.effort = \"xhigh\"\n\n",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Write code\"\nclaude.model = \"claude-opus-5-5\"\n",
        "claude.effort = \"high\"\ndependencies = [\"prd\"]\n",
    ));
    let step_only = f
        .task(Some("code"), Some(json!({"prd": {"effort": "low"}})))
        .await;
    let both = f
        .task(
            Some("code"),
            Some(json!({"model": "claude-sonnet-5-5", "prd": {"model": "claude-fable-5-1"}})),
        )
        .await;
    let server = f.spawn_with_concurrency(1, 1, &[]);

    f.wait_for(step_only.id, TaskStatus::Finished, "code").await;
    f.wait_for(both.id, TaskStatus::Finished, "code").await;

    server.stop().await;
    assert_eq!(
        f.runs(),
        [
            "-p --model claude-opus-4-6 --effort low --permission-mode auto --output-format stream-json --verbose",
            "-p --model claude-opus-5-5 --effort high --permission-mode auto --output-format stream-json --verbose",
            "-p --model claude-fable-5-1 --effort xhigh --permission-mode auto --output-format stream-json --verbose",
            "-p --model claude-sonnet-5-5 --effort high --permission-mode auto --output-format stream-json --verbose",
        ]
    );
    assert_eq!(
        f.prompts(),
        ["Write PRD", "Write code", "Write PRD", "Write code"]
    );
}

#[tokio::test]
async fn invalid_override_drafts_task_without_starting_claude() {
    let f = Fixture::new("").await;
    let cases = [
        (
            "greeting",
            json!({"user_name": "Alex", "model": ""}),
            "invalid override 'model': model must contain a non-whitespace character",
        ),
        (
            "greeting",
            json!({"user_name": "Alex", "model": 5}),
            "invalid override 'model': expected a string, got 5",
        ),
        (
            "farewell",
            json!({"farewell": {"model": " "}}),
            "invalid override 'farewell.model': model must contain a non-whitespace character",
        ),
        (
            "farewell",
            json!({"effort": "extreme"}),
            "invalid override 'effort': invalid effort 'extreme': expected one of low, ",
        ),
        (
            "farewell",
            json!({"farewell": {"effort": "extreme"}}),
            "invalid override 'farewell.effort': invalid effort 'extreme': expected one of low, ",
        ),
        (
            "greeting",
            json!({"user_name": "Alex", "farewell": {"model": 5}}),
            "invalid override 'farewell.model': expected a string, got 5",
        ),
    ];
    let mut tasks = Vec::new();
    for (step, properties, _) in &cases {
        tasks.push(f.task(Some(step), Some(properties.clone())).await);
    }
    let server = f.spawn_with_interval(1, &[]);

    for (task, (step, _, _)) in tasks.iter().zip(&cases) {
        let drafted = f.wait_for(task.id, TaskStatus::Draft, step).await;
        assert_eq!(drafted.properties, task.properties);
    }

    let stderr = stderr(&server.stop().await);
    assert!(!f.started());
    for (task, (step, _, reason)) in tasks.iter().zip(&cases) {
        let expected = format!("task {}: step '{step}' finished: {reason}", task.id);
        assert!(stderr.contains(&expected), "{stderr}");
    }
}

#[tokio::test]
async fn override_keys_are_not_template_variables() {
    let f = Fixture::new("").await;
    f.workflow(
        &[
            step("hello", "Hello {{ name }}"),
            step("echo", "{{ model }}"),
        ]
        .concat(),
    );
    let echo = f
        .task(Some("echo"), Some(json!({"model": "claude-fable-5-1"})))
        .await;
    let hello = f
        .task(
            Some("hello"),
            Some(json!({"model": "claude-fable-5-1", "name": "Alice"})),
        )
        .await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(echo.id, TaskStatus::Draft, "echo").await;
    f.wait_for(hello.id, TaskStatus::Finished, "hello").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains(&format!(
            "task {}: step 'echo' finished: failed to render prompt: ",
            echo.id
        )),
        "{stderr}"
    );
    assert_eq!(
        f.runs(),
        [
            "-p --model claude-fable-5-1 --effort xhigh --permission-mode auto --output-format stream-json --verbose"
        ]
    );
    assert_eq!(f.prompts(), ["Hello Alice"]);
}

#[tokio::test]
async fn passes_git_worktree_to_every_step_in_project_directory() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\n",
        "claude.prompt = \"My name is {{ user_name }}. What is yours?\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"OK, bye!\"\n",
        "dependencies = [\"greeting\"]\n",
    ));
    let worktree = f
        .task(
            Some("farewell"),
            Some(json!({"user_name": "Alex", "git_worktree": "feat-x"})),
        )
        .await;
    let null = f
        .task(
            Some("farewell"),
            Some(json!({"user_name": "Alex", "git_worktree": null})),
        )
        .await;
    let server = f.spawn_with_concurrency(1, 1, &[]);

    let finished = f
        .wait_for(worktree.id, TaskStatus::Finished, "farewell")
        .await;
    f.wait_for(null.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert_eq!(
        f.runs(),
        [
            "-p --model claude-opus-5-5 --effort xhigh --permission-mode auto --output-format stream-json --verbose -w feat-x",
            "-p --model claude-opus-5-5 --effort xhigh --permission-mode auto --output-format stream-json --verbose -w feat-x",
            DEFAULT_ARGS,
            DEFAULT_ARGS,
        ]
    );
    assert_eq!(f.prompts(), [GREETING, FAREWELL, GREETING, FAREWELL]);
    assert_eq!(
        f.cwds(),
        [f.work_dir(), f.work_dir(), f.work_dir(), f.work_dir()]
    );
    assert_eq!(finished.properties, worktree.properties);
}

#[tokio::test]
async fn invalid_git_worktree_drafts_task_without_starting_claude() {
    let f = Fixture::new("").await;
    let cases = [
        (json!(""), "invalid worktree name '': must not be empty"),
        (
            json!("-x"),
            "invalid worktree name '-x': must not start with '-'",
        ),
        (
            json!("../escape"),
            "invalid worktree name '../escape': must not contain '.' or '..' segments",
        ),
        (json!(42), "expected a string, got 42"),
    ];
    let mut tasks = Vec::new();
    for (worktree, _) in &cases {
        let properties = json!({"user_name": "Alex", "git_worktree": worktree});
        tasks.push(f.task(Some("greeting"), Some(properties)).await);
    }
    let server = f.spawn_with_interval(1, &[]);

    for task in &tasks {
        let drafted = f.wait_for(task.id, TaskStatus::Draft, "greeting").await;
        assert_eq!(drafted.properties, task.properties);
        assert!(
            drafted.passed_steps.is_empty(),
            "{:?}",
            drafted.passed_steps
        );
    }

    let stderr = stderr(&server.stop().await);
    assert!(!f.started());
    for (task, (_, problem)) in tasks.iter().zip(&cases) {
        let expected = format!(
            "task {}: step 'greeting' finished: invalid 'git_worktree': {problem}",
            task.id
        );
        assert!(stderr.contains(&expected), "{stderr}");
    }
}

#[tokio::test]
async fn runs_dependencies_in_order_before_target_step() {
    let f = Fixture::new("").await;
    f.workflow(PIPELINE);
    let task = f
        .task(
            Some("write_code"),
            Some(json!({
                "feature_name": "feat-x",
                "prd_file": "prd/feat-x.md",
                "create_worktree": {"model": "claude-haiku-5-5"},
            })),
        )
        .await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f
        .wait_for(task.id, TaskStatus::Finished, "write_code")
        .await;

    let stripped = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(
        f.prompts(),
        [
            CREATE_WORKTREE,
            CHECKOUT_BRANCH,
            WRITE_PRD,
            SETUP_ENVIRONMENT,
            WRITE_CODE
        ]
    );
    assert_eq!(finished.passed_steps, PIPELINE_STEPS);
    assert_eq!(finished.properties, task.properties);
    let runs = f.runs();
    assert!(runs[0].contains("--model claude-haiku-5-5"), "{runs:?}");
    assert!(runs[1].contains("--model claude-opus-5-5"), "{runs:?}");
    assert!(
        stripped.starts_with(concat!(
            "server started\n",
            "task 1: started, target step 'write_code'\n",
            "task 1: step 'create_worktree' started\n",
            "task 1: step 'create_worktree' finished: success\n",
            "task 1: step 'checkout_branch' started\n",
        )),
        "{stripped}"
    );
    assert!(
        stripped.ends_with(concat!(
            "task 1: step 'write_code' started\n",
            "task 1: step 'write_code' finished: success\n",
            "task 1: finished, now FINISHED: target step 'write_code' passed\n",
        )),
        "{stripped}"
    );
    assert!(
        !stripped.contains("started, target step 'write_code'\ntask 1: started,"),
        "task start line should appear only once: {stripped}"
    );
}

#[tokio::test]
async fn failed_dependency_cancels_task_keeping_passed_steps() {
    let f = Fixture::new(&format!(
        r#"if [ "$prompt" = "{CHECKOUT_BRANCH}" ] && [ ! -e "$dir/failed" ]; then touch "$dir/failed"; exit 3; fi"#
    ))
    .await;
    f.workflow(PIPELINE);
    let task = f.task(Some("write_code"), feature()).await;
    let server = f.spawn_with_interval(1, &[]);

    let cancelled = f
        .wait_for(task.id, TaskStatus::Cancelled, "write_code")
        .await;
    assert_eq!(cancelled.passed_steps, ["create_worktree"]);
    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            status: Some(TaskStatus::Active),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    let finished = f
        .wait_for(task.id, TaskStatus::Finished, "write_code")
        .await;

    let stripped = strip_timestamps(&stderr(&server.stop().await));
    assert!(
        stripped.contains(concat!(
            "task 1: step 'checkout_branch' started\n",
            "task 1: step 'checkout_branch' finished: exit code 3\n",
            "task 1: finished, now CANCELLED: step 'checkout_branch' failed\n",
        )),
        "{stripped}"
    );
    assert_eq!(
        f.prompts(),
        [
            CREATE_WORKTREE,
            CHECKOUT_BRANCH,
            CHECKOUT_BRANCH,
            WRITE_PRD,
            SETUP_ENVIRONMENT,
            WRITE_CODE
        ]
    );
    assert_eq!(finished.passed_steps, PIPELINE_STEPS);
}

#[tokio::test]
async fn skips_dependencies_already_passed() {
    let f = Fixture::new("").await;
    f.workflow(PIPELINE);
    let cases: [(&[&str], &[&str]); 2] = [
        (
            &["create_worktree", "checkout_branch", "write_prd"],
            &[
                "create_worktree",
                "checkout_branch",
                "write_prd",
                "setup_environment",
                "write_code",
            ],
        ),
        (
            &["write_prd"],
            &[
                "write_prd",
                "create_worktree",
                "checkout_branch",
                "setup_environment",
                "write_code",
            ],
        ),
    ];
    let mut tasks = Vec::new();
    for (passed, _) in cases {
        let task = f.task(Some("write_code"), feature()).await;
        let passed_steps = passed.iter().map(|&step| step.to_owned()).collect();
        f.storage
            .update_task(TaskUpdate {
                id: task.id,
                passed_steps: Some(passed_steps),
                ..TaskUpdate::default()
            })
            .await
            .unwrap();
        tasks.push(task);
    }
    let server = f.spawn_with_concurrency(1, 1, &[]);

    for (task, (_, expected)) in tasks.iter().zip(cases) {
        let finished = f
            .wait_for(task.id, TaskStatus::Finished, "write_code")
            .await;
        assert_eq!(finished.passed_steps, expected);
    }

    server.stop().await;
    assert_eq!(
        f.prompts(),
        [
            SETUP_ENVIRONMENT,
            WRITE_CODE,
            CREATE_WORKTREE,
            CHECKOUT_BRANCH,
            SETUP_ENVIRONMENT,
            WRITE_CODE
        ]
    );
}

#[tokio::test]
async fn target_success_finishes_task_without_advancement() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"prepare\"\nclaude.prompt = \"Prepare\"\n\n",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Code\"\ndependencies = [\"prepare\"]\n\n",
        "[[steps]]\nname = \"review\"\nclaude.prompt = \"Review\"\ndependencies = [\"prepare\", \"code\"]\n",
    ));
    let task = f.task(Some("code"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "code").await;

    let stripped = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(f.prompts(), ["Prepare", "Code"]);
    assert_eq!(finished.passed_steps, ["prepare", "code"]);
    assert!(
        stripped.contains(concat!(
            "task 1: step 'code' started\n",
            "task 1: step 'code' finished: success\n",
            "task 1: finished, now FINISHED: target step 'code' passed\n",
        )),
        "{stripped}"
    );
}

#[tokio::test]
async fn finished_task_reruns_toward_new_target_step() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"prepare\"\nclaude.prompt = \"Prepare\"\n\n",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Code\"\ndependencies = [\"prepare\"]\n\n",
        "[[steps]]\nname = \"review\"\nclaude.prompt = \"Review\"\ndependencies = [\"prepare\", \"code\"]\n",
    ));
    let task = f.task(Some("code"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "code").await;
    assert_eq!(finished.passed_steps, ["prepare", "code"]);

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            target_step: Some("review".to_owned()),
            status: Some(TaskStatus::Active),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    let reviewed = f.wait_for(task.id, TaskStatus::Finished, "review").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["Prepare", "Code", "Review"]);
    assert_eq!(reviewed.passed_steps, ["prepare", "code", "review"]);
}

#[tokio::test]
async fn renders_nested_properties() {
    let f = Fixture::new("").await;
    f.workflow(&step("review", "Review {{ git.branch }}"));
    let task = f
        .task(Some("review"), Some(json!({"git": {"branch": "feat-x"}})))
        .await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "review").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["Review feat-x"]);
}

#[tokio::test]
async fn renders_task_and_project_ids_from_the_garage_object() {
    let f = Fixture::new("").await;
    f.workflow(&step(
        "review",
        "{{ garage.task_id }}/{{ garage.project_id }}",
    ));
    f.add_project(&f.work_dir()).await;
    let project_id = f.add_project(&f.work_dir()).await;
    for _ in 0..6 {
        f.add_task(NewTask {
            project_id: f.project_id,
            ..NewTask::default()
        })
        .await;
    }
    let task = f
        .add_task(NewTask {
            project_id,
            target_step: Some("review".to_owned()),
            status: Some(TaskStatus::Active),
            ..NewTask::default()
        })
        .await;
    assert_eq!((task.id, project_id), (7, 3));
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "review").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["7/3"]);
}

#[tokio::test]
async fn stored_garage_property_does_not_shadow_the_garage_object() {
    let f = Fixture::new("").await;
    f.workflow(&step("review", "{{ garage.task_id }} {{ branch }}"));
    let task = f
        .task(Some("review"), Some(json!({"branch": "feat-x"})))
        .await;
    let pool = sqlx::SqlitePool::connect(&sqlite_url(&f.path("garage.db")))
        .await
        .unwrap();
    sqlx::query("UPDATE tasks SET properties = jsonb(?1) WHERE id = ?2")
        .bind(json!({"garage": {"task_id": 99}, "branch": "feat-x"}).to_string())
        .bind(task.id)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "review").await;

    server.stop().await;
    assert_eq!(f.prompts(), [format!("{} feat-x", task.id)]);
    assert_eq!(
        finished.properties,
        Some(json!({"garage": {"task_id": 99}, "branch": "feat-x"}))
    );
}

#[tokio::test]
async fn old_garage_variables_draft_the_task() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"task\"\nclaude.prompt = \"{{ garage_task_id }}\"\n\n",
        "[[steps]]\nname = \"project\"\nclaude.prompt = \"{{ garage_project_id }}\"\n",
    ));
    let by_task = f.task(Some("task"), Some(json!({}))).await;
    let by_project = f.task(Some("project"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(by_task.id, TaskStatus::Draft, "task").await;
    f.wait_for(by_project.id, TaskStatus::Draft, "project")
        .await;

    let stderr = stderr(&server.stop().await);
    assert!(!f.started());
    assert!(stderr.contains("garage_task_id"), "{stderr}");
    assert!(stderr.contains("garage_project_id"), "{stderr}");
}

#[tokio::test]
async fn property_set_with_dotted_key_renders_in_prompt() {
    let f = Fixture::new("").await;
    f.workflow(&step("review", "Review {{ specs.proposal_path }}"));
    let task = f.task(Some("review"), None).await;
    let id = task.id.to_string();
    let output = f
        .command()
        .args([
            "tasks",
            "set-property",
            "--id",
            &id,
            "--key",
            "specs.proposal_path",
            "./p.md",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "review").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["Review ./p.md"]);
    assert_eq!(
        finished.properties,
        Some(json!({"specs": {"proposal_path": "./p.md"}}))
    );
}

#[tokio::test]
async fn git_properties_set_by_client_render_in_prompt() {
    let f = Fixture::new("").await;
    f.workflow(&step("review", "Review {{ git.branch }}"));
    let task = f.task(Some("review"), Some(json!({"a": 1}))).await;
    let id = task.id.to_string();
    let output = f
        .command()
        .args([
            "tasks",
            "update",
            "--id",
            &id,
            "--properties",
            r#"{"git": {"branch": "x"}}"#,
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "review").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["Review x"]);
}

#[tokio::test]
async fn runs_oldest_task_through_its_workflow_first() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\nclaude.prompt = \"greeting {{ user_name }}\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"farewell {{ user_name }}\"\n",
        "dependencies = [\"greeting\"]\n",
    ));
    let one = f
        .task(Some("farewell"), Some(json!({"user_name": "one"})))
        .await;
    let two = f
        .task(Some("farewell"), Some(json!({"user_name": "two"})))
        .await;
    let server = f.spawn_with_concurrency(1, 1, &[]);

    f.wait_for(one.id, TaskStatus::Finished, "farewell").await;
    f.wait_for(two.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert_eq!(
        f.prompts(),
        [
            "greeting one",
            "farewell one",
            "greeting two",
            "farewell two"
        ]
    );
}

#[tokio::test]
async fn skips_active_tasks_without_a_workflow_step() {
    let f = Fixture::new("").await;
    let no_step = f.task(None, alex()).await;
    let unknown = f.task(Some("unknown"), alex()).await;
    let blank = f.task(Some(""), alex()).await;
    let known = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(known.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    for task in [no_step, unknown, blank] {
        assert_eq!(f.get(task.id).await, task);
        assert!(!stderr.contains(&format!("task {}", task.id)), "{stderr}");
    }
    assert_eq!(f.prompts(), [FAREWELL]);
}

#[tokio::test]
async fn never_runs_inactive_tasks() {
    let f = Fixture::new("").await;
    let mut inactive = Vec::new();
    for status in [
        TaskStatus::Draft,
        TaskStatus::Finished,
        TaskStatus::Cancelled,
    ] {
        let task = f
            .add_task(NewTask {
                project_id: f.project_id,
                target_step: Some("greeting".to_owned()),
                status: Some(status),
                properties: alex(),
                ..NewTask::default()
            })
            .await;
        inactive.push(task);
    }
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    server.stop().await;
    for task in inactive {
        assert_eq!(f.get(task.id).await, task);
    }
    assert_eq!(f.prompts(), [FAREWELL]);
}

#[tokio::test]
async fn picks_up_newly_activated_task_within_interval() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let draft = f
        .add_task(NewTask {
            project_id: f.project_id,
            target_step: Some("farewell".to_owned()),
            ..NewTask::default()
        })
        .await;
    let server = f.spawn_with_interval(2, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    let activated = Instant::now();
    f.storage
        .update_task(TaskUpdate {
            id: draft.id,
            status: Some(TaskStatus::Active),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    f.wait_for(draft.id, TaskStatus::Finished, "farewell").await;

    assert!(
        activated.elapsed() < Duration::from_millis(3500),
        "task should run within one poll interval after becoming ACTIVE"
    );
    server.stop().await;
}

#[tokio::test]
async fn runs_one_claude_at_a_time_with_concurrency_one() {
    let f = Fixture::new(concat!(
        r#"mkdir "$dir/lock" || touch "$dir/overlap"; "#,
        r#"sleep 0.2; rmdir "$dir/lock""#
    ))
    .await;
    let one = f.task(Some("farewell"), None).await;
    let two = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_concurrency(1, 1, &[]);

    f.wait_for(one.id, TaskStatus::Finished, "farewell").await;
    f.wait_for(two.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert_eq!(f.prompts().len(), 2);
    assert!(!f.stub_has("overlap"));
}

#[tokio::test]
async fn missing_variable_drafts_task_without_starting_claude() {
    let f = Fixture::new("").await;
    let mut tasks = Vec::new();
    for properties in [
        None,
        Some(json!({})),
        Some(Value::Null),
        Some(json!([1, 2])),
    ] {
        tasks.push(f.task(Some("greeting"), properties).await);
    }
    let server = f.spawn_with_interval(1, &[]);

    for task in &tasks {
        let drafted = f.wait_for(task.id, TaskStatus::Draft, "greeting").await;
        assert_eq!(drafted.properties, task.properties);
    }

    let stderr = stderr(&server.stop().await);
    assert!(!f.started());
    for task in &tasks {
        let expected = format!(
            "task {}: step 'greeting' finished: failed to render prompt: ",
            task.id
        );
        assert!(stderr.contains(&expected), "{stderr}");
    }
    assert!(stderr.contains("user_name"), "{stderr}");
}

#[tokio::test]
async fn runs_prompt_without_variables_when_properties_are_missing() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert_eq!(f.prompts(), [FAREWELL]);
}

#[tokio::test]
async fn non_zero_exit_cancels_task_on_its_step() {
    let f = Fixture::new("exit 3").await;
    let task = f.task(Some("greeting"), alex()).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Cancelled, "greeting").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("task 1: step 'greeting' finished: exit code 3"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: finished, now CANCELLED: step 'greeting' failed"),
        "{stderr}"
    );
    assert_eq!(f.prompts(), [GREETING]);
}

#[tokio::test]
async fn missing_claude_cancels_tasks_and_keeps_running() {
    let f = Fixture::new("").await;
    let empty = TempDir::new().unwrap();
    let one = f.task(Some("farewell"), None).await;
    let two = f.task(Some("greeting"), alex()).await;
    let mut server = Server::start(
        f.command()
            .arg("run")
            .env("GARAGE_RUNNER_INTERVAL", "1")
            .env("PATH", empty.path()),
    );

    f.wait_for(one.id, TaskStatus::Cancelled, "farewell").await;
    f.wait_for(two.id, TaskStatus::Cancelled, "greeting").await;

    assert!(server.is_running());
    let stderr = stderr(&server.stop().await);
    assert!(stderr.contains("failed to start claude"), "{stderr}");
}

#[tokio::test]
async fn empty_rendered_prompt_cancels_task() {
    let f = Fixture::new("").await;
    f.workflow(&step("echo", "{{ user_name }}"));
    let task = f.task(Some("echo"), Some(json!({"user_name": ""}))).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Cancelled, "echo").await;

    let stderr = stderr(&server.stop().await);
    assert!(!f.started());
    assert!(stderr.contains("prompt must not be empty"), "{stderr}");
}

#[tokio::test]
async fn reactivated_task_reruns_failed_step() {
    let f = Fixture::new(r#"[ -e "$dir/failed" ] || { touch "$dir/failed"; exit 3; }"#).await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    f.wait_for(task.id, TaskStatus::Cancelled, "farewell").await;

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            status: Some(TaskStatus::Active),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;
    server.stop().await;
    assert_eq!(f.prompts(), [FAREWELL, FAREWELL]);
}

#[tokio::test]
async fn logs_claude_output_lines_between_progress_lines() {
    let f = Fixture::new("echo out; sleep 0.2; echo err >&2").await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let output = server.stop().await;
    assert_eq!(stdout(&output), "");
    assert_eq!(
        strip_timestamps(&stderr(&output)),
        concat!(
            "server started\n",
            "task 1: started, target step 'farewell'\n",
            "task 1: step 'farewell' started\n",
            "task 1: step 'farewell' claude: out\n",
            "task 1: step 'farewell' claude stderr: err\n",
            "task 1: step 'farewell' finished: success\n",
            "task 1: finished, now FINISHED: target step 'farewell' passed\n",
        )
    );
}

#[tokio::test]
async fn exits_at_once_on_signal_when_idle() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let f = Fixture::new("").await;
        let task = f.task(Some("farewell"), None).await;
        let server = f.spawn_with_interval(60, &[]);
        f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

        let signalled = Instant::now();
        server.signal(signal);
        let output = server.finish().await;

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(
            signalled.elapsed() < Duration::from_secs(1),
            "server should exit promptly after {signal} when no tasks are running"
        );
    }
}

#[tokio::test]
async fn interrupt_stops_running_claude_and_keeps_task_active() {
    let f = Fixture::new(WAIT_FOR_SIGNAL).await;
    let running = f.task(Some("greeting"), alex()).await;
    let next = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_concurrency(1, 1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    server.signal(libc::SIGINT);
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(
        stderr.contains("task 1: step 'greeting' finished: interrupted"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: stopped, still ACTIVE: step 'greeting' interrupted"),
        "{stderr}"
    );
    let kept = f.get(running.id).await;
    assert_eq!(
        (kept.status, kept.target_step.as_deref()),
        (TaskStatus::Active, Some("greeting"))
    );
    assert!(kept.passed_steps.is_empty(), "{:?}", kept.passed_steps);
    assert_eq!(f.get(next.id).await, next);
    assert_eq!(f.prompts(), [GREETING]);
    assert!(!is_running(f.stub_pid()));
}

#[tokio::test]
async fn claude_handling_termination_keeps_task_active() {
    let f = Fixture::new(r#"trap 'exit 0' TERM; touch "$dir/ready"; while :; do sleep 0.1; done"#)
        .await;
    let running = f.task(Some("greeting"), alex()).await;
    let next = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_concurrency(1, 1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    server.signal(libc::SIGTERM);
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let kept = f.get(running.id).await;
    assert_eq!(
        (kept.status, kept.target_step.as_deref()),
        (TaskStatus::Active, Some("greeting"))
    );
    assert!(kept.passed_steps.is_empty(), "{:?}", kept.passed_steps);
    assert_eq!(f.get(next.id).await, next);
    assert_eq!(f.prompts(), [GREETING]);
    assert!(!is_running(f.stub_pid()));
}

#[tokio::test]
async fn single_esc_prints_hint_and_keeps_running() {
    let f = Fixture::new("").await;
    let first = f.task(Some("farewell"), None).await;
    let mut server = f.spawn_with_interval(1, &[]);
    f.wait_for(first.id, TaskStatus::Finished, "farewell").await;

    server.type_keys(ESC);
    let second = f.task(Some("farewell"), None).await;
    f.wait_for(second.id, TaskStatus::Finished, "farewell")
        .await;

    let stderr = stderr(&server.stop().await);
    assert_eq!(stderr.matches(HINT).count(), 1, "{stderr}");
    assert!(!stderr.contains(WAITING), "{stderr}");
    assert_eq!(f.prompts(), [FAREWELL, FAREWELL]);
}

#[tokio::test]
async fn double_esc_exits_at_once_when_idle() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let mut server = f.spawn_with_interval(60, &[]);
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let pressed = Instant::now();
    server.type_keys(ESC);
    server.type_keys(ESC);
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        pressed.elapsed() < Duration::from_secs(1),
        "server should exit promptly after double-Esc when no tasks are running"
    );
    let stderr = stderr(&output);
    assert!(
        stderr.contains("task 1: step 'farewell' started"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: step 'farewell' finished: success"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: finished, now FINISHED: target step 'farewell' passed"),
        "{stderr}"
    );
    assert!(stderr.contains(HINT), "{stderr}");
}

#[tokio::test]
async fn double_esc_saves_result_of_running_step_then_exits() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\n",
        "claude.prompt = \"My name is {{ user_name }}. What is yours?\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"OK, bye!\"\n",
        "dependencies = [\"greeting\"]\n",
    ));
    let running = f.task(Some("farewell"), alex()).await;
    let next = f.task(Some("farewell"), None).await;
    let mut server = f.spawn_with_concurrency(1, 1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    server.type_keys(ESC);
    server.type_keys(ESC);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(server.is_running());
    f.write("bin/release", "");
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(
        stderr.contains("task 1: step 'greeting' started"),
        "{stderr}"
    );
    assert!(stderr.contains(HINT), "{stderr}");
    assert!(stderr.contains(WAITING), "{stderr}");
    assert!(
        stderr.contains("task 1: step 'greeting' finished: success"),
        "{stderr}"
    );
    let saved = f.get(running.id).await;
    assert_eq!(
        (saved.status, saved.target_step.as_deref()),
        (TaskStatus::Active, Some("farewell"))
    );
    assert_eq!(saved.passed_steps, ["greeting"]);
    assert_eq!(f.get(next.id).await, next);
    assert_eq!(f.prompts(), [GREETING]);
    assert!(!is_running(f.stub_pid()));
}

#[tokio::test]
async fn double_esc_saves_failure_of_running_step_then_exits() {
    let f = Fixture::new(
        r#"touch "$dir/ready"; while [ ! -e "$dir/release" ]; do sleep 0.05; done; exit 3"#,
    )
    .await;
    let running = f.task(Some("greeting"), alex()).await;
    let mut server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    server.type_keys(ESC);
    server.type_keys(ESC);
    f.write("bin/release", "");
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(
        stderr.contains("task 1: step 'greeting' finished: exit code 3"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: finished, now CANCELLED: step 'greeting' failed"),
        "{stderr}"
    );
    let saved = f.get(running.id).await;
    assert_eq!(
        (saved.status, saved.target_step.as_deref()),
        (TaskStatus::Cancelled, Some("greeting"))
    );
    assert!(saved.passed_steps.is_empty(), "{:?}", saved.passed_steps);
}

#[tokio::test]
async fn signal_while_waiting_for_running_task_still_stops_claude() {
    let f = Fixture::new(WAIT_FOR_SIGNAL).await;
    let running = f.task(Some("greeting"), alex()).await;
    let mut server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;
    server.type_keys(ESC);
    server.type_keys(ESC);
    tokio::time::sleep(Duration::from_millis(300)).await;

    server.signal(libc::SIGINT);
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(stderr.contains(WAITING), "{stderr}");
    assert!(
        stderr.contains("task 1: step 'greeting' finished: interrupted"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: stopped, still ACTIVE: step 'greeting' interrupted"),
        "{stderr}"
    );
    let kept = f.get(running.id).await;
    assert_eq!(
        (kept.status, kept.target_step.as_deref()),
        (TaskStatus::Active, Some("greeting"))
    );
    assert!(kept.passed_steps.is_empty(), "{:?}", kept.passed_steps);
    assert!(!is_running(f.stub_pid()));
}

#[tokio::test]
async fn esc_presses_further_apart_than_window_do_not_exit() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let mut server = f.spawn_with_interval(1, &[]);
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.type_keys(ESC);
    tokio::time::sleep(Duration::from_millis(1600)).await;
    server.type_keys(ESC);
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(server.is_running());
    let stderr = stderr(&server.stop().await);
    assert_eq!(stderr.matches(HINT).count(), 2, "{stderr}");
}

#[tokio::test]
async fn escape_sequences_are_not_esc_presses() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let mut server = f.spawn_with_interval(1, &[]);
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.type_keys(b"\x1b[A\x1b[A\x1bOB");
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(server.is_running());
    let stderr = stderr(&server.stop().await);
    assert!(!stderr.contains(HINT), "{stderr}");
}

#[tokio::test]
async fn cancelled_task_during_run_is_not_overwritten() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    let task = f.task(Some("greeting"), alex()).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            status: Some(TaskStatus::Cancelled),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    f.write("bin/release", "");

    let output = server.stop().await;

    let cancelled = f.get(task.id).await;
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
    assert!(
        cancelled.passed_steps.is_empty(),
        "{:?}",
        cancelled.passed_steps
    );
    let stderr = stderr(&output);
    assert!(
        stderr.contains("task 1: finished, now CANCELLED: status changed during step 'greeting'"),
        "{stderr}"
    );
}

#[tokio::test]
async fn step_self_drafts_during_execution() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    let task = f.task(Some("greeting"), alex()).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            status: Some(TaskStatus::Draft),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    f.write("bin/release", "");

    let output = server.stop().await;

    let drafted = f.get(task.id).await;
    assert_eq!(drafted.status, TaskStatus::Draft);
    assert!(
        drafted.passed_steps.is_empty(),
        "{:?}",
        drafted.passed_steps
    );
    let stderr = stderr(&output);
    assert!(
        stderr.contains("task 1: finished, now DRAFT: status changed during step 'greeting'"),
        "{stderr}"
    );
}

#[tokio::test]
async fn step_updates_properties_during_execution() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            properties: Some(json!({"enriched": true})),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    f.write("bin/release", "");

    let finished = f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert_eq!(finished.properties, Some(json!({"enriched": true})));
    assert_eq!(finished.passed_steps, ["farewell"]);
}

#[tokio::test]
async fn undecodable_task_row_does_not_block_other_tasks() {
    let f = Fixture::new("").await;
    let db_path = f.path("garage.db");
    let sql = format!(
        "INSERT INTO tasks (project_id, name, status, target_step, passed_steps, properties, created_at, updated_at) \
         VALUES ({}, 'bad', 'ACTIVE', 'greeting', '\"not-an-array\"', NULL, 0, 0)",
        f.project_id
    );
    std::process::Command::new("sqlite3")
        .arg(&db_path)
        .arg(&sql)
        .output()
        .unwrap();
    let good = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(good.id, TaskStatus::Finished, "farewell").await;
    server.stop().await;

    assert_eq!(f.prompts(), [FAREWELL]);
}

#[tokio::test]
async fn large_prompt_is_passed_via_stdin() {
    let f = Fixture::new("").await;
    let big_value = "x".repeat(256 * 1024);
    let properties = json!({"user_name": big_value});
    f.workflow("[[steps]]\nname = \"greeting\"\nclaude.prompt = \"{{ user_name }}\"\n");
    let task = f.task(Some("greeting"), Some(properties)).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "greeting").await;
    server.stop().await;

    let prompts = f.prompts();
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].len() >= 256 * 1024,
        "prompt length {} is too small",
        prompts[0].len()
    );
}

#[tokio::test]
async fn runs_tasks_concurrently() {
    let f = Fixture::new(
        r#"touch "$dir/started_${prompt}"; while [ ! -e "$dir/release" ]; do sleep 0.05; done"#,
    )
    .await;
    f.workflow(&step("run", "{{ name }}"));
    let a = f.task(Some("run"), Some(json!({"name": "a"}))).await;
    let b = f.task(Some("run"), Some(json!({"name": "b"}))).await;
    let c = f.task(Some("run"), Some(json!({"name": "c"}))).await;
    let server = f.spawn_with_interval(1, &[]);

    wait_until(|| f.stub_has("started_a") && f.stub_has("started_b") && f.stub_has("started_c"))
        .await;
    f.write("bin/release", "");

    f.wait_for(a.id, TaskStatus::Finished, "run").await;
    f.wait_for(b.id, TaskStatus::Finished, "run").await;
    f.wait_for(c.id, TaskStatus::Finished, "run").await;
    server.stop().await;
}

#[tokio::test]
async fn concurrency_limits_parallel_tasks() {
    let f = Fixture::new(concat!(
        r#"if mkdir "$dir/slot_1" 2>/dev/null; then slot=slot_1; "#,
        r#"elif mkdir "$dir/slot_2" 2>/dev/null; then slot=slot_2; "#,
        r#"else touch "$dir/overflow"; exit 0; fi; "#,
        r#"touch "$dir/started_${prompt}"; sleep 0.3; rmdir "$dir/$slot""#
    ))
    .await;
    f.workflow(&step("run", "{{ name }}"));
    let tasks = [
        f.task(Some("run"), Some(json!({"name": "a"}))).await,
        f.task(Some("run"), Some(json!({"name": "b"}))).await,
        f.task(Some("run"), Some(json!({"name": "c"}))).await,
        f.task(Some("run"), Some(json!({"name": "d"}))).await,
    ];
    let server = f.spawn_with_concurrency(1, 2, &[]);

    for task in &tasks {
        f.wait_for(task.id, TaskStatus::Finished, "run").await;
    }
    server.stop().await;

    assert!(!f.stub_has("overflow"), "more than 2 tasks ran at once");
    for name in ["a", "b", "c", "d"] {
        assert!(f.stub_has(&format!("started_{name}")), "{name}");
    }
}

#[tokio::test]
async fn does_not_run_same_task_twice_concurrently() {
    let f = Fixture::new(
        r#"printf '%s\n' "$prompt" >> "$dir/dispatch_log"; while [ ! -e "$dir/release" ]; do sleep 0.05; done"#,
    )
    .await;
    f.workflow(&step("run", "{{ name }}"));
    let task = f.task(Some("run"), Some(json!({"name": "solo"}))).await;
    let server = f.spawn_with_interval(1, &[]);

    tokio::time::sleep(Duration::from_millis(2500)).await;
    f.write("bin/release", "");
    f.wait_for(task.id, TaskStatus::Finished, "run").await;
    server.stop().await;

    let log = fs::read_to_string(f.path("bin/dispatch_log")).unwrap();
    assert_eq!(
        log.lines().filter(|line| *line == "solo").count(),
        1,
        "task was dispatched more than once: {log}"
    );
}

#[tokio::test]
async fn signal_stops_all_concurrent_tasks() {
    let f =
        Fixture::new(r#"trap 'exit 130' INT; touch "$dir/started_${prompt}"; exec sleep 30"#).await;
    f.workflow(&step("run", "{{ name }}"));
    let a = f.task(Some("run"), Some(json!({"name": "a"}))).await;
    let b = f.task(Some("run"), Some(json!({"name": "b"}))).await;
    let server = f.spawn_with_interval(1, &[]);

    wait_until(|| f.stub_has("started_a") && f.stub_has("started_b")).await;
    server.signal(libc::SIGINT);
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let a = f.get(a.id).await;
    let b = f.get(b.id).await;
    assert_eq!(a.status, TaskStatus::Active);
    assert_eq!(b.status, TaskStatus::Active);
    assert!(a.passed_steps.is_empty(), "{:?}", a.passed_steps);
    assert!(b.passed_steps.is_empty(), "{:?}", b.passed_steps);
}

#[tokio::test]
async fn double_esc_saves_results_of_all_concurrent_tasks() {
    let f = Fixture::new(
        r#"touch "$dir/started_${prompt}"; while [ ! -e "$dir/release" ]; do sleep 0.05; done"#,
    )
    .await;
    f.workflow(&step("run", "{{ name }}"));
    let a = f.task(Some("run"), Some(json!({"name": "a"}))).await;
    let b = f.task(Some("run"), Some(json!({"name": "b"}))).await;
    let mut server = f.spawn_with_interval(1, &[]);

    wait_until(|| f.stub_has("started_a") && f.stub_has("started_b")).await;
    server.type_keys(ESC);
    server.type_keys(ESC);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(server.is_running());

    f.write("bin/release", "");
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(stderr.contains(WAITING), "{stderr}");
    let a = f.get(a.id).await;
    let b = f.get(b.id).await;
    assert_eq!(a.status, TaskStatus::Finished);
    assert_eq!(b.status, TaskStatus::Finished);
    assert_eq!(a.passed_steps, ["run"]);
    assert_eq!(b.passed_steps, ["run"]);
}

#[tokio::test]
async fn double_esc_starts_no_queued_task_when_a_slot_frees_up() {
    let f = Fixture::new(
        r#"touch "$dir/started_${prompt}"; while [ ! -e "$dir/release_${prompt}" ]; do sleep 0.05; done"#,
    )
    .await;
    f.workflow(&step("run", "{{ name }}"));
    let a = f.task(Some("run"), Some(json!({"name": "a"}))).await;
    let b = f.task(Some("run"), Some(json!({"name": "b"}))).await;
    let queued = f.task(Some("run"), Some(json!({"name": "c"}))).await;
    let mut server = f.spawn_with_concurrency(1, 2, &[]);
    wait_until(|| f.stub_has("started_a") && f.stub_has("started_b")).await;

    server.type_keys(ESC);
    server.type_keys(ESC);
    tokio::time::sleep(Duration::from_millis(300)).await;
    f.write("bin/release_a", "");
    tokio::time::sleep(Duration::from_millis(1500)).await;

    assert!(server.is_running());
    assert!(!f.stub_has("started_c"), "queued task started after Esc");
    f.write("bin/release_b", "");
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(stderr.contains(WAITING), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "task {}: finished, now FINISHED: target step 'run' passed",
            a.id
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "task {}: finished, now FINISHED: target step 'run' passed",
            b.id
        )),
        "{stderr}"
    );
    assert!(
        !stderr.contains(&format!("task {}: step", queued.id)),
        "{stderr}"
    );
    assert!(!f.stub_has("started_c"));
    assert_eq!(f.get(queued.id).await, queued);
}

#[tokio::test]
async fn every_log_line_starts_with_a_timestamp() {
    let f = Fixture::new("echo err >&2").await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let plain = strip_ansi(&stderr(&server.stop().await));
    for line in plain.lines() {
        let is_server_log =
            line.contains("task ") || line.contains("server started") || line.contains("Waiting");
        if is_server_log {
            assert!(line.starts_with("20"), "log line missing timestamp: {line}");
        }
    }
}

#[tokio::test]
async fn emits_start_message_before_checking_tasks() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stripped = strip_timestamps(&stderr(&server.stop().await));
    let start_pos = stripped.find("server started").expect("no start message");
    let task_pos = stripped.find("task ").expect("no task message");
    assert!(
        start_pos < task_pos,
        "start message not before tasks:\n{stripped}"
    );
}

#[tokio::test]
async fn named_task_includes_name_in_log_lines() {
    let f = Fixture::new("").await;
    let task = f
        .add_task(NewTask {
            project_id: f.project_id,
            name: Some("deploy-api".to_owned()),
            target_step: Some("farewell".to_owned()),
            status: Some(TaskStatus::Active),
            ..NewTask::default()
        })
        .await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    let label = format!("task {} 'deploy-api'", task.id);
    assert!(
        stderr.contains(&format!("{label}: step 'farewell' started")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("{label}: step 'farewell' finished: success")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "{label}: finished, now FINISHED: target step 'farewell' passed"
        )),
        "{stderr}"
    );
}

#[tokio::test]
async fn unnamed_task_shows_only_id_in_log_lines() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains(&format!("task {}: step 'farewell' started", task.id)),
        "{stderr}"
    );
    assert!(
        !stderr.contains(&format!("task {} '", task.id)),
        "unnamed task should not have a name in log lines: {stderr}"
    );
}

#[tokio::test]
async fn sigusr1_reloads_workflow_and_wakes_idle_server() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(60, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    f.workflow(&step("custom", "Custom prompt"));
    let task = f.task(Some("custom"), None).await;
    let reloaded = Instant::now();
    server.signal(libc::SIGUSR1);
    f.wait_for(task.id, TaskStatus::Finished, "custom").await;

    assert!(
        reloaded.elapsed() < Duration::from_secs(5),
        "successful reload while idle should wake the poll loop and run the new task promptly"
    );
    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("workflow 'garage_workflow.toml' loaded"),
        "{stderr}"
    );
    assert_eq!(f.prompts(), [FAREWELL, "Custom prompt"]);
}

#[tokio::test]
async fn reload_accepts_models_unknown_to_garage() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(60, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    f.workflow("[[steps]]\nname = \"future\"\nclaude.prompt = \"Future\"\nclaude.model = \"claude-opus-6-0\"\n");
    let task = f.task(Some("future"), None).await;
    server.signal(libc::SIGUSR1);
    f.wait_for(task.id, TaskStatus::Finished, "future").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("workflow 'garage_workflow.toml' loaded"),
        "{stderr}"
    );
    assert_eq!(
        f.runs(),
        [
            DEFAULT_ARGS,
            "-p --model claude-opus-6-0 --effort xhigh --permission-mode auto --output-format stream-json --verbose",
        ]
    );
}

#[tokio::test]
async fn sigusr1_during_running_step_reloads_without_interrupting() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\n",
        "claude.prompt = \"My name is {{ user_name }}. What is yours?\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"OK, bye!\"\n",
        "dependencies = [\"greeting\"]\n",
    ));
    let task = f.task(Some("farewell"), alex()).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\nclaude.prompt = \"{{ user_name }}\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"Reloaded!\"\n",
        "dependencies = [\"greeting\"]\n",
    ));
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(is_running(f.stub_pid()));

    f.write("bin/release", "");
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("workflow 'garage_workflow.toml' loaded"),
        "{stderr}"
    );
    assert_eq!(f.prompts()[0], GREETING);
    assert_eq!(f.prompts()[1], "Reloaded!");
}

#[tokio::test]
async fn sigusr1_with_missing_file_keeps_current_workflow() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(60, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    fs::remove_file(f.path("garage_workflow.toml")).unwrap();
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;

    f.workflow(EXAMPLE);
    let task = f.task(Some("farewell"), None).await;
    server.signal(libc::SIGUSR1);
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(stderr.contains("cannot read workflow file"), "{stderr}");
    assert!(
        stderr.contains("workflow 'garage_workflow.toml' loaded"),
        "{stderr}"
    );
    assert_eq!(f.prompts(), [FAREWELL, FAREWELL]);
}

#[tokio::test]
async fn sigusr1_with_invalid_content_keeps_current_workflow() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(60, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    f.workflow(
        "[[steps]]\nname = \"a\"\nclaude.prompt = \"Hi\"\ndependencies = [\"b\"]\n\n\
         [[steps]]\nname = \"b\"\nclaude.prompt = \"Bye\"\ndependencies = [\"a\"]\n",
    );
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;

    f.workflow(EXAMPLE);
    let task = f.task(Some("farewell"), None).await;
    server.signal(libc::SIGUSR1);
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(stderr.contains("dependencies form a cycle"), "{stderr}");
    assert!(
        stderr.contains("workflow 'garage_workflow.toml' loaded"),
        "{stderr}"
    );
    assert_eq!(f.prompts(), [FAREWELL, FAREWELL]);
}

#[tokio::test]
async fn r_key_reloads_workflow() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let mut server = f.spawn_with_interval(60, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    f.workflow(&step("custom", "Custom prompt"));
    let task = f.task(Some("custom"), None).await;
    server.type_keys(b"r");
    f.wait_for(task.id, TaskStatus::Finished, "custom").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("workflow 'garage_workflow.toml' loaded"),
        "{stderr}"
    );
    assert_eq!(f.prompts(), [FAREWELL, "Custom prompt"]);
}

#[tokio::test]
async fn alt_r_does_not_trigger_reload() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let mut server = f.spawn_with_interval(1, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    server.type_keys(b"\x1br");
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(server.is_running());
    let stderr = stderr(&server.stop().await);
    assert!(
        !stderr.contains("workflow 'garage_workflow.toml' loaded"),
        "Alt+r should not trigger reload: {stderr}"
    );
}

#[tokio::test]
async fn failed_reload_while_idle_does_not_wake_server() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(60, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    let task = f.task(Some("farewell"), None).await;
    fs::remove_file(f.path("garage_workflow.toml")).unwrap();
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(f.get(task.id).await.status, TaskStatus::Active);
    assert_eq!(f.prompts().len(), 1);
    server.stop().await;
}

#[tokio::test]
async fn task_start_line_before_first_step_only() {
    let f = Fixture::new("").await;
    f.workflow(PIPELINE);
    let task = f.task(Some("write_code"), feature()).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "write_code")
        .await;

    let stripped = strip_timestamps(&stderr(&server.stop().await));
    let start_count = stripped
        .matches("task 1: started, target step 'write_code'")
        .count();
    assert_eq!(start_count, 1, "expected one task start line: {stripped}");
    for step in PIPELINE_STEPS {
        assert!(
            stripped.contains(&format!("task 1: step '{step}' started")),
            "missing step start for {step}: {stripped}"
        );
        assert!(
            stripped.contains(&format!("task 1: step '{step}' finished: success")),
            "missing step finish for {step}: {stripped}"
        );
    }
    assert!(
        stripped.contains("task 1: finished, now FINISHED: target step 'write_code' passed"),
        "{stripped}"
    );
}

#[tokio::test]
async fn step_lines_never_contain_target_step_text() {
    let f = Fixture::new("").await;
    f.workflow(PIPELINE);
    let task = f.task(Some("write_code"), feature()).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "write_code")
        .await;

    let stripped = strip_timestamps(&stderr(&server.stop().await));
    for line in stripped.lines() {
        let is_step_line = line.contains("step '")
            && !line.contains("finished, now")
            && !line.contains("stopped,")
            && !line.contains("started, target step");
        if is_step_line {
            assert!(
                !line.contains("target step"),
                "step line should not contain 'target step': {line}"
            );
        }
    }
}

#[tokio::test]
async fn claude_output_lines_name_the_step() {
    let f = Fixture::new("echo out; echo err >&2").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\n",
        "claude.prompt = \"My name is {{ user_name }}. What is yours?\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"OK, bye!\"\n",
        "dependencies = [\"greeting\"]\n",
    ));
    let task = f.task(Some("farewell"), alex()).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("task 1: step 'greeting' claude: out\n"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: step 'farewell' claude stderr: err\n"),
        "{stderr}"
    );
}

#[tokio::test]
async fn restart_begins_new_task_run() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;
    server.stop().await;

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            status: Some(TaskStatus::Active),
            passed_steps: Some(Vec::new()),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    let server2 = f.spawn_with_interval(1, &[]);
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server2.stop().await);
    assert!(
        stderr.contains("task 1: started, target step 'farewell'"),
        "restart should begin a new task run: {stderr}"
    );
    assert!(
        stderr.contains("task 1: step 'farewell' started"),
        "{stderr}"
    );
}

#[tokio::test]
async fn dependency_success_does_not_end_task_run() {
    let f = Fixture::new("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\n",
        "claude.prompt = \"My name is {{ user_name }}. What is yours?\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"OK, bye!\"\n",
        "dependencies = [\"greeting\"]\n",
    ));
    let task = f.task(Some("farewell"), alex()).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stripped = strip_timestamps(&stderr(&server.stop().await));
    assert!(
        stripped.contains(concat!(
            "task 1: step 'greeting' finished: success\n",
            "task 1: step 'farewell' started\n",
        )),
        "no task finish or task start line between dependency and next step: {stripped}"
    );
    assert!(
        !stripped.contains("task 1: step 'greeting' finished: success\ntask 1: finished,"),
        "dependency success should not produce a task finish line: {stripped}"
    );
}

#[tokio::test]
async fn task_finish_line_on_failed_dependency() {
    let f = Fixture::new("exit 3").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\n",
        "claude.prompt = \"My name is {{ user_name }}. What is yours?\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"OK, bye!\"\n",
        "dependencies = [\"greeting\"]\n",
    ));
    let task = f.task(Some("farewell"), alex()).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Cancelled, "farewell").await;

    let stripped = strip_timestamps(&stderr(&server.stop().await));
    assert!(
        stripped.contains(concat!(
            "task 1: started, target step 'farewell'\n",
            "task 1: step 'greeting' started\n",
            "task 1: step 'greeting' finished: exit code 3\n",
            "task 1: finished, now CANCELLED: step 'greeting' failed\n",
        )),
        "{stripped}"
    );
    assert!(
        !stripped.contains("step 'farewell' started"),
        "farewell should not have started: {stripped}"
    );
}

#[tokio::test]
async fn null_passed_steps_task_completes_without_rerun() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let db_path = f.path("garage.db");
    std::process::Command::new("sqlite3")
        .arg(&db_path)
        .arg(format!(
            "UPDATE tasks SET passed_steps = NULL WHERE id = {}",
            task.id
        ))
        .output()
        .unwrap();
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert_eq!(finished.passed_steps, ["farewell"]);
    assert_eq!(f.prompts(), [FAREWELL]);
}

#[tokio::test]
async fn target_step_change_during_run_is_preserved() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    f.workflow(concat!(
        "[[steps]]\nname = \"greeting\"\n",
        "claude.prompt = \"My name is {{ user_name }}. What is yours?\"\n\n",
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"OK, bye!\"\n",
        "dependencies = [\"greeting\"]\n\n",
        "[[steps]]\nname = \"review\"\nclaude.prompt = \"Review\"\n",
        "dependencies = [\"greeting\", \"farewell\"]\n",
    ));
    let task = f.task(Some("farewell"), alex()).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            target_step: Some("review".to_owned()),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    f.write("bin/release", "");

    let finished = f.wait_for(task.id, TaskStatus::Finished, "review").await;

    server.stop().await;
    assert_eq!(finished.target_step.as_deref(), Some("review"));
    assert_eq!(f.prompts(), [GREETING, FAREWELL, "Review"]);
}

#[tokio::test]
async fn name_change_during_run_is_preserved() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            name: Some("renamed".to_owned()),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    f.write("bin/release", "");

    let finished = f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert_eq!(finished.name.as_deref(), Some("renamed"));
    assert_eq!(finished.passed_steps, ["farewell"]);
}

#[tokio::test]
async fn project_change_during_run_is_preserved() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    let other_work = f.path("other_work");
    std::fs::create_dir(&other_work).unwrap();
    let other_project = f.add_project(other_work.to_str().unwrap()).await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            project_id: Some(other_project),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    f.write("bin/release", "");

    let finished = f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    server.stop().await;
    assert_eq!(finished.project_id, other_project);
    assert_eq!(finished.passed_steps, ["farewell"]);
}

#[tokio::test]
async fn crash_recovery_respects_status_change() {
    let f = Fixture::new(WAIT_FOR_SIGNAL).await;
    let task = f.task(Some("greeting"), alex()).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            status: Some(TaskStatus::Cancelled),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    server.signal(libc::SIGINT);
    let output = server.finish().await;

    let kept = f.get(task.id).await;
    assert_eq!(kept.status, TaskStatus::Cancelled);
    let stderr = stderr(&output);
    assert!(
        stderr.contains("status changed during step 'greeting'"),
        "{stderr}"
    );
}

#[tokio::test]
async fn log_lines_reflect_post_save_target_step() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("finished, now FINISHED: target step 'farewell' passed"),
        "{stderr}"
    );
}

#[tokio::test]
async fn save_failure_stops_server_with_non_zero_exit() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    let task = f
        .add_task(NewTask {
            project_id: f.project_id,
            name: Some("deploy-api".to_owned()),
            target_step: Some("farewell".to_owned()),
            status: Some(TaskStatus::Active),
            ..NewTask::default()
        })
        .await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    let db_path = f.path("garage.db");
    std::process::Command::new("sqlite3")
        .arg(&db_path)
        .arg("CREATE TRIGGER prevent_task_update BEFORE UPDATE ON tasks BEGIN SELECT RAISE(ABORT, 'save blocked by test'); END;")
        .output()
        .unwrap();
    f.write("bin/release", "");
    let output = server.finish().await;

    std::process::Command::new("sqlite3")
        .arg(&db_path)
        .arg("DROP TRIGGER IF EXISTS prevent_task_update;")
        .output()
        .unwrap();
    let exit_code = output.status.code().unwrap();
    assert_ne!(exit_code, 0, "expected non-zero exit code");
    let stderr = stderr(&output);
    assert!(
        stderr.contains(&format!(
            "server stopping: failed to save the result of task {} 'deploy-api'",
            task.id
        )),
        "{stderr}"
    );
    let kept = f.get(task.id).await;
    assert_eq!(kept.status, TaskStatus::Active);
    assert!(kept.passed_steps.is_empty(), "{:?}", kept.passed_steps);
}

#[tokio::test]
async fn save_failure_lets_running_steps_finish() {
    let f = Fixture::new(
        r#"touch "$dir/started_${prompt}"; while [ ! -e "$dir/release_${prompt}" ]; do sleep 0.05; done"#,
    )
    .await;
    f.workflow(&step("run", "{{ name }}"));
    let a = f.task(Some("run"), Some(json!({"name": "a"}))).await;
    let b = f.task(Some("run"), Some(json!({"name": "b"}))).await;
    let queued = f.task(Some("run"), Some(json!({"name": "c"}))).await;
    let server = f.spawn_with_concurrency(1, 2, &[]);
    wait_until(|| f.stub_has("started_a") && f.stub_has("started_b")).await;

    let db_path = f.path("garage.db");
    std::process::Command::new("sqlite3")
        .arg(&db_path)
        .arg("CREATE TRIGGER prevent_task_update BEFORE UPDATE ON tasks BEGIN SELECT RAISE(ABORT, 'save blocked by test'); END;")
        .output()
        .unwrap();
    f.write("bin/release_a", "");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(
        !f.stub_has("started_c"),
        "queued task should not start after save failure"
    );
    f.write("bin/release_b", "");
    let output = server.finish().await;

    std::process::Command::new("sqlite3")
        .arg(&db_path)
        .arg("DROP TRIGGER IF EXISTS prevent_task_update;")
        .output()
        .unwrap();
    let exit_code = output.status.code().unwrap();
    assert_ne!(exit_code, 0, "expected non-zero exit code");
    let stderr = stderr(&output);
    assert!(
        stderr.contains("server stopping:"),
        "missing stop log: {stderr}"
    );
    let a_kept = f.get(a.id).await;
    let b_kept = f.get(b.id).await;
    assert_eq!(a_kept.status, TaskStatus::Active);
    assert_eq!(b_kept.status, TaskStatus::Active);
    assert!(a_kept.passed_steps.is_empty(), "{:?}", a_kept.passed_steps);
    assert!(b_kept.passed_steps.is_empty(), "{:?}", b_kept.passed_steps);
    assert!(f.stub_has("started_a"));
    assert!(f.stub_has("started_b"));
    assert!(!f.stub_has("started_c"));
    assert_eq!(f.get(queued.id).await.status, TaskStatus::Active);
}

#[tokio::test]
async fn lost_task_stays_active_after_restart() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    let db_path = f.path("garage.db");
    std::process::Command::new("sqlite3")
        .arg(&db_path)
        .arg("CREATE TRIGGER prevent_task_update BEFORE UPDATE ON tasks BEGIN SELECT RAISE(ABORT, 'save blocked by test'); END;")
        .output()
        .unwrap();
    f.write("bin/release", "");
    let output = server.finish().await;
    assert_ne!(output.status.code().unwrap(), 0);

    std::process::Command::new("sqlite3")
        .arg(&db_path)
        .arg("DROP TRIGGER IF EXISTS prevent_task_update;")
        .output()
        .unwrap();
    let kept = f.get(task.id).await;
    assert_eq!(kept.status, TaskStatus::Active);
    assert!(kept.passed_steps.is_empty(), "{:?}", kept.passed_steps);

    let server2 = f.spawn_with_interval(1, &[]);
    let finished = f.wait_for(task.id, TaskStatus::Finished, "farewell").await;
    server2.stop().await;

    assert_eq!(finished.passed_steps, ["farewell"]);
}

const DEFAULT_PROPERTIES: &str = r#"[properties]
model = "claude-opus-4-6"
effort = "low"
git_base_branch = "origin/main"

"#;

fn args(model: &str, effort: &str) -> String {
    format!(
        "-p --model {model} --effort {effort} --permission-mode auto --output-format stream-json --verbose"
    )
}

#[tokio::test]
async fn invalid_properties_exit_with_1_naming_the_key() {
    let f = Fixture::new("").await;
    let task = f.task(Some("greeting"), alex()).await;
    let cases = [
        (
            "model = \"\"",
            "properties.model: model must contain a non-whitespace character",
        ),
        (
            "model = \"  \"",
            "properties.model: model must contain a non-whitespace character",
        ),
        ("model = 4", "properties.model: expected a string, got 4"),
        (
            "effort = \"extreme\"",
            "properties.effort: invalid effort 'extreme': expected one of low, medium, high, xhigh, max",
        ),
        (
            "garage = \"x\"",
            "properties.garage: the 'garage' key is reserved for Garage",
        ),
        (
            "[properties.garage]\ntask_id = 1",
            "properties.garage: the 'garage' key is reserved for Garage",
        ),
        (
            "[properties.greeting]\nmodel = \"claude-fable-5-1\"",
            "properties.greeting: key is the name of step #1; set the settings of a step in the step itself",
        ),
        (
            "git_worktree = \"-x\"",
            "properties.git_worktree: invalid worktree name '-x': must not start with '-'",
        ),
        (
            "git_worktree = 1",
            "properties.git_worktree: expected a string, got 1",
        ),
        (
            "released = 2026-01-01",
            "properties.released: date and time values have no JSON equivalent",
        ),
    ];

    for (properties, violation) in cases {
        f.workflow(&format!("[properties]\n{properties}\n\n{EXAMPLE}"));

        let stderr = fails(&f.run(&[]).await, 1);

        assert!(
            stderr.starts_with(&format!(
                "error: workflow file 'garage_workflow.toml' is invalid:\n  {violation}\n"
            )),
            "{properties}: {stderr}"
        );
    }
    assert!(!f.started());
    assert_eq!(f.get(task.id).await, task);
}

#[tokio::test]
async fn workflow_without_properties_runs_with_built_in_defaults() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "[properties]\ngit_base_branch = \"origin/main\"\n\n{}",
        step("plain", "Plain")
    ));
    let with_block = f.task(Some("plain"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    f.wait_for(with_block.id, TaskStatus::Finished, "plain")
        .await;
    server.stop().await;

    f.workflow(&step("plain", "Plain"));
    let without_block = f.task(Some("plain"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    f.wait_for(without_block.id, TaskStatus::Finished, "plain")
        .await;
    server.stop().await;

    assert_eq!(f.runs(), [DEFAULT_ARGS, DEFAULT_ARGS]);
}

#[tokio::test]
async fn default_model_and_effort_apply_below_step_and_task_settings() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "{DEFAULT_PROPERTIES}{}{}",
        "[[steps]]\nname = \"prd\"\nclaude.prompt = \"Write PRD\"\n\n",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"Write code\"\nclaude.model = \"claude-sonnet-5-5\"\nclaude.effort = \"high\"\ndependencies = [\"prd\"]\n",
    ));
    let plain = f.task(Some("code"), None).await;
    let task_wide = f
        .task(Some("code"), Some(json!({"model": "claude-fable-5-1"})))
        .await;
    let per_step = f
        .task(
            Some("code"),
            Some(json!({"prd": {"model": "claude-fable-5-1"}})),
        )
        .await;
    let server = f.spawn_with_concurrency(1, 1, &[]);

    for task in [&plain, &task_wide, &per_step] {
        let finished = f.wait_for(task.id, TaskStatus::Finished, "code").await;
        assert_eq!(finished.properties, task.properties);
    }

    server.stop().await;
    assert_eq!(
        f.runs(),
        [
            args("claude-opus-4-6", "low"),
            args("claude-sonnet-5-5", "high"),
            args("claude-fable-5-1", "low"),
            args("claude-fable-5-1", "high"),
            args("claude-fable-5-1", "low"),
            args("claude-sonnet-5-5", "high"),
        ]
    );
}

#[tokio::test]
async fn default_model_is_passed_to_claude_unchanged() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "[properties]\nmodel = \"CLAUDE-OPUS-6-0\"\n\n{}",
        step("plain", "Plain")
    ));
    let task = f.task(Some("plain"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "plain").await;

    server.stop().await;
    assert_eq!(f.runs(), [args("CLAUDE-OPUS-6-0", "xhigh")]);
}

#[tokio::test]
async fn default_model_is_not_a_template_variable() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "{DEFAULT_PROPERTIES}{}",
        step("show", "{{ model }}")
    ));
    let task = f.task(Some("show"), Some(json!({}))).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Draft, "show").await;

    let stderr = stderr(&server.stop().await);
    assert!(!f.started());
    assert!(
        stderr.contains(&format!(
            "task {}: step 'show' finished: failed to render prompt: ",
            task.id
        )),
        "{stderr}"
    );
}

#[tokio::test]
async fn default_properties_render_when_the_task_does_not_set_them() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "{DEFAULT_PROPERTIES}{}",
        step(
            "rebase",
            "Rebase on {{ git_base_branch }} for task {{ garage.task_id }}"
        )
    ));
    let missing = f.task(Some("rebase"), None).await;
    let own = f
        .task(
            Some("rebase"),
            Some(json!({"git_base_branch": "origin/dev"})),
        )
        .await;
    let server = f.spawn_with_concurrency(1, 1, &[]);

    for task in [&missing, &own] {
        let finished = f.wait_for(task.id, TaskStatus::Finished, "rebase").await;
        assert_eq!(finished.properties, task.properties);
    }

    server.stop().await;
    assert_eq!(
        f.prompts(),
        [
            format!("Rebase on origin/main for task {}", missing.id),
            format!("Rebase on origin/dev for task {}", own.id),
        ]
    );
}

#[tokio::test]
async fn nested_default_properties_merge_with_task_objects() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "[properties.git]\nbase_branch = \"origin/main\"\nremote = \"origin\"\n\n{}{}",
        step(
            "merged",
            "{{ git.base_branch }} {{ git.remote }} {{ git.branch }}"
        ),
        step("replaced", "{{ git.remote }}"),
    ));
    let merged = f
        .task(
            Some("merged"),
            Some(json!({"git": {"base_branch": "origin/dev", "branch": "feature"}})),
        )
        .await;
    let replaced = f.task(Some("replaced"), Some(json!({"git": "none"}))).await;
    let server = f.spawn_with_concurrency(1, 1, &[]);

    f.wait_for(merged.id, TaskStatus::Finished, "merged").await;
    let drafted = f.wait_for(replaced.id, TaskStatus::Draft, "replaced").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["origin/dev origin feature"]);
    assert_eq!(drafted.properties, replaced.properties);
}

#[tokio::test]
async fn default_git_worktree_is_used_when_the_task_has_none() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "[properties]\ngit_worktree = \"shared\"\n\n{}",
        step("plain", "Plain")
    ));
    let default = f.task(Some("plain"), None).await;
    let own = f
        .task(Some("plain"), Some(json!({"git_worktree": "feat-x"})))
        .await;
    let server = f.spawn_with_concurrency(1, 1, &[]);

    f.wait_for(default.id, TaskStatus::Finished, "plain").await;
    f.wait_for(own.id, TaskStatus::Finished, "plain").await;

    server.stop().await;
    assert_eq!(
        f.runs(),
        [
            format!("{DEFAULT_ARGS} -w shared"),
            format!("{DEFAULT_ARGS} -w feat-x"),
        ]
    );
    assert_eq!(f.cwds(), [f.work_dir(), f.work_dir()]);
}

#[tokio::test]
async fn default_properties_are_not_stored_in_the_task() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "{DEFAULT_PROPERTIES}{}",
        step("rebase", "Rebase on {{ git_base_branch }}")
    ));
    let task = f.task(Some("rebase"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "rebase").await;

    server.stop().await;
    let output = f
        .command()
        .args(["tasks", "get", "--id", &task.id.to_string()])
        .output()
        .unwrap();
    let tasks = succeeds(&output);
    assert_eq!(tasks[0]["properties"], Value::Null, "{tasks}");
    assert_eq!(f.prompts(), ["Rebase on origin/main"]);
}

#[tokio::test]
async fn reload_with_invalid_properties_keeps_current_workflow() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(60, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    f.workflow(&format!("[properties]\neffort = \"extreme\"\n\n{EXAMPLE}"));
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;

    f.workflow(EXAMPLE);
    let task = f.task(Some("farewell"), None).await;
    server.signal(libc::SIGUSR1);
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains(
            "properties.effort: invalid effort 'extreme': expected one of low, medium, high, xhigh, max"
        ),
        "{stderr}"
    );
    assert_eq!(f.runs(), [DEFAULT_ARGS, DEFAULT_ARGS]);
}

#[tokio::test]
async fn reloaded_default_model_applies_to_the_next_step_of_an_active_task() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    let pipeline = |model: &str| {
        format!(
            "[properties]\nmodel = \"{model}\"\n\n{}{}",
            step("greeting", "Hello"),
            "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"Bye\"\ndependencies = [\"greeting\"]\n",
        )
    };
    f.workflow(&pipeline("claude-opus-4-6"));
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    f.workflow(&pipeline("claude-opus-5-5"));
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(is_running(f.stub_pid()));

    f.write("bin/release", "");
    let finished = f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("workflow 'garage_workflow.toml' loaded"),
        "{stderr}"
    );
    assert_eq!(
        f.runs(),
        [
            args("claude-opus-4-6", "xhigh"),
            args("claude-opus-5-5", "xhigh")
        ]
    );
    assert_eq!(finished.passed_steps, ["greeting", "farewell"]);
}

const HOLD: &str = r#"touch "$dir/started_${prompt}"; while [ ! -e "$dir/release_${prompt}" ]; do sleep 0.05; done"#;

fn queued_step(queues: &str) -> String {
    format!("[[steps]]\nname = \"run\"\nclaude.prompt = \"{{{{ name }}}}\"\nqueues = {queues}\n")
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Option<Value> properties signature used by Fixture::task"
)]
fn named(name: &str, extra: Value) -> Option<Value> {
    let mut properties = json!({ "name": name });
    if let (Value::Object(properties), Value::Object(extra)) = (&mut properties, extra) {
        properties.extend(extra);
    }
    Some(properties)
}

fn release(f: &Fixture, name: &str) {
    f.write(&format!("bin/release_{name}"), "");
}

fn started(f: &Fixture, name: &str) -> bool {
    f.stub_has(&format!("started_{name}"))
}

fn count(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

async fn task_in(f: &Fixture, project_id: i64, properties: Option<Value>) -> Task {
    f.add_task(NewTask {
        project_id,
        target_step: Some("run".to_owned()),
        status: Some(TaskStatus::Active),
        properties,
        ..NewTask::default()
    })
    .await
}

#[tokio::test]
async fn shared_queue_runs_one_step_and_postpones_the_other_without_logging() {
    let f = Fixture::new(HOLD).await;
    f.workflow(&queued_step(r#"["tests"]"#));
    let a = f.task(Some("run"), named("a", json!({}))).await;
    let b = f.task(Some("run"), named("b", json!({}))).await;
    let server = f.spawn_with_interval(1, &[]);

    wait_until(|| started(&f, "a")).await;
    let postponed = f.wait_postponed(b.id, b.next_process_at).await;
    assert_postponed(&postponed, &b);

    f.make_ready(b.id).await;
    let postponed_again = f.wait_postponed(b.id, Utc::now()).await;
    assert_postponed(&postponed_again, &b);
    assert!(!started(&f, "b"));

    release(&f, "a");
    let finished = f.wait_for(a.id, TaskStatus::Finished, "run").await;
    assert_eq!(finished.next_process_at, a.next_process_at);
    assert!(!started(&f, "b"));
    release(&f, "b");
    f.make_ready(b.id).await;
    f.wait_for(b.id, TaskStatus::Finished, "run").await;

    let stderr = stderr(&server.stop().await);
    assert_eq!(f.prompts(), ["a", "b"]);
    assert_eq!(
        count(&stderr, "task 2: started, target step 'run'"),
        1,
        "{stderr}"
    );
    assert_eq!(count(&stderr, "task 2: step 'run' started"), 1, "{stderr}");
    assert_eq!(count(&stderr, "task 2:"), 4, "{stderr}");
    let b_start = stderr.find("task 2: started").unwrap();
    let a_finish = stderr.find("task 1: finished, now FINISHED").unwrap();
    assert!(a_finish < b_start, "{stderr}");
}

#[tokio::test]
async fn failed_step_frees_its_queue() {
    let f = Fixture::new(&format!(r#"{HOLD}; [ "$prompt" != a ]"#)).await;
    f.workflow(&queued_step(r#"["tests"]"#));
    let a = f.task(Some("run"), named("a", json!({}))).await;
    let b = f.task(Some("run"), named("b", json!({}))).await;
    release(&f, "b");
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| started(&f, "a")).await;
    f.wait_postponed(b.id, b.next_process_at).await;

    release(&f, "a");
    f.wait_for(a.id, TaskStatus::Cancelled, "run").await;
    f.make_ready(b.id).await;
    f.wait_for(b.id, TaskStatus::Finished, "run").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("task 1: finished, now CANCELLED: step 'run' failed"),
        "{stderr}"
    );
    assert_eq!(f.prompts(), ["a", "b"]);
}

#[tokio::test]
async fn templated_queues_separate_worktrees() {
    let f = Fixture::new(HOLD).await;
    f.workflow(&queued_step(r#"["{{ git.worktree }}-code"]"#));
    let w1 = f
        .task(Some("run"), named("a", json!({"git": {"worktree": "w1"}})))
        .await;
    let w2 = f
        .task(Some("run"), named("b", json!({"git": {"worktree": "w2"}})))
        .await;
    let w1_again = f
        .task(Some("run"), named("c", json!({"git": {"worktree": "w1"}})))
        .await;
    let server = f.spawn_with_interval(1, &[]);

    wait_until(|| started(&f, "a") && started(&f, "b")).await;
    let postponed = f
        .wait_postponed(w1_again.id, w1_again.next_process_at)
        .await;
    assert_postponed(&postponed, &w1_again);
    assert!(!started(&f, "c"));

    release(&f, "a");
    release(&f, "b");
    f.wait_for(w1.id, TaskStatus::Finished, "run").await;
    f.wait_for(w2.id, TaskStatus::Finished, "run").await;
    server.stop().await;
    assert!(!started(&f, "c"));
}

#[tokio::test]
async fn failed_lock_releases_the_queues_taken_for_the_attempt() {
    let f = Fixture::new(HOLD).await;
    f.workflow(&queued_step(r#"["{{ first }}", "{{ second }}"]"#));
    let holds_b = f
        .task(
            Some("run"),
            named("a", json!({"first": "b", "second": "b"})),
        )
        .await;
    let wants_b_and_a = f
        .task(
            Some("run"),
            named("b", json!({"first": "b", "second": "a"})),
        )
        .await;
    let wants_a = f
        .task(
            Some("run"),
            named("c", json!({"first": "a", "second": "a"})),
        )
        .await;
    let server = f.spawn_with_interval(1, &[]);

    wait_until(|| started(&f, "a") && started(&f, "c")).await;
    let postponed = f
        .wait_postponed(wants_b_and_a.id, wants_b_and_a.next_process_at)
        .await;
    assert_postponed(&postponed, &wants_b_and_a);
    assert!(!started(&f, "b"));

    release(&f, "a");
    release(&f, "c");
    f.wait_for(holds_b.id, TaskStatus::Finished, "run").await;
    let finished = f.wait_for(wants_a.id, TaskStatus::Finished, "run").await;
    assert_eq!(finished.next_process_at, wants_a.next_process_at);
    server.stop().await;
}

#[tokio::test]
async fn same_queues_in_a_different_order_do_not_deadlock() {
    let f = Fixture::new(HOLD).await;
    f.workflow(&queued_step(r#"["{{ first }}", "{{ second }}"]"#));
    let a = f
        .task(
            Some("run"),
            named("a", json!({"first": "x", "second": "y"})),
        )
        .await;
    let b = f
        .task(
            Some("run"),
            named("b", json!({"first": "y", "second": "x"})),
        )
        .await;
    let server = f.spawn_with_interval(1, &[]);

    wait_until(|| started(&f, "a")).await;
    let postponed = f.wait_postponed(b.id, b.next_process_at).await;
    assert_postponed(&postponed, &b);

    release(&f, "a");
    release(&f, "b");
    f.wait_for(a.id, TaskStatus::Finished, "run").await;
    f.make_ready(b.id).await;
    f.wait_for(b.id, TaskStatus::Finished, "run").await;
    server.stop().await;
    assert_eq!(f.prompts(), ["a", "b"]);
}

#[tokio::test]
async fn step_with_free_queues_starts_without_delay() {
    let f = Fixture::new("").await;
    f.workflow(&queued_step(r#"["tests", "{{ name }}-code"]"#));
    let task = f.task(Some("run"), named("a", json!({}))).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "run").await;

    server.stop().await;
    assert_eq!(finished.next_process_at, task.next_process_at);
    assert_eq!(f.prompts(), ["a"]);
}

#[tokio::test]
async fn missing_queue_variable_drafts_task_without_taking_a_lock() {
    let f = Fixture::new("").await;
    f.workflow(&queued_step(r#"["tests", "{{ lock }}"]"#));
    let missing = f.task(Some("run"), named("a", json!({}))).await;
    let other = f
        .task(Some("run"), named("b", json!({"lock": "other"})))
        .await;
    let server = f.spawn_with_interval(1, &[]);

    let drafted = f.wait_for(missing.id, TaskStatus::Draft, "run").await;
    let finished = f.wait_for(other.id, TaskStatus::Finished, "run").await;

    let stderr = stderr(&server.stop().await);
    assert_eq!(drafted.next_process_at, missing.next_process_at);
    assert_eq!(finished.next_process_at, other.next_process_at);
    assert_eq!(f.prompts(), ["b"]);
    assert!(
        stderr.contains(
            "task 1: step 'run' finished: failed to render queue '{{ lock }}' of step 'run': "
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: finished, now DRAFT: step 'run' failed"),
        "{stderr}"
    );
}

#[tokio::test]
async fn queue_rendering_to_a_blank_name_drafts_task() {
    let f = Fixture::new("").await;
    f.workflow(&queued_step(r#"["{{ lock }}"]"#));
    let task = f.task(Some("run"), named("a", json!({"lock": ""}))).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Draft, "run").await;

    let stderr = stderr(&server.stop().await);
    assert!(!f.started());
    assert!(
        stderr.contains(
            "task 1: step 'run' finished: queue '{{ lock }}' of step 'run' renders to a blank name"
        ),
        "{stderr}"
    );
}

#[tokio::test]
async fn queues_render_with_default_properties() {
    let f = Fixture::new(HOLD).await;
    f.workflow(&format!(
        "[properties]\ngit_base_branch = \"origin/main\"\n\n{}",
        queued_step(r#"["{{ git_base_branch }}-x"]"#)
    ));
    let default = f.task(Some("run"), named("a", json!({}))).await;
    let same = f
        .task(
            Some("run"),
            named("b", json!({"git_base_branch": "origin/main"})),
        )
        .await;
    let other = f
        .task(
            Some("run"),
            named("c", json!({"git_base_branch": "origin/dev"})),
        )
        .await;
    let server = f.spawn_with_interval(1, &[]);

    wait_until(|| started(&f, "a") && started(&f, "c")).await;
    let postponed = f.wait_postponed(same.id, same.next_process_at).await;
    assert_postponed(&postponed, &same);
    assert!(!started(&f, "b"));

    release(&f, "a");
    release(&f, "c");
    f.wait_for(default.id, TaskStatus::Finished, "run").await;
    f.wait_for(other.id, TaskStatus::Finished, "run").await;
    server.stop().await;
}

#[tokio::test]
async fn missing_project_directory_postpones_task_without_taking_a_lock() {
    let f = Fixture::new("").await;
    f.workflow(&queued_step(r#"["tests"]"#));
    let gone = f.path("gone");
    let project_id = f.add_project(gone.to_str().unwrap()).await;
    let waiting = task_in(&f, project_id, named("a", json!({}))).await;
    let other = f.task(Some("run"), named("b", json!({}))).await;
    let server = f.spawn_with_interval(1, &[]);

    let postponed = f.wait_postponed(waiting.id, waiting.next_process_at).await;
    let finished = f.wait_for(other.id, TaskStatus::Finished, "run").await;
    assert_postponed(&postponed, &waiting);
    assert_eq!(finished.next_process_at, other.next_process_at);
    assert_eq!(f.prompts(), ["b"]);

    fs::create_dir(&gone).unwrap();
    f.make_ready(waiting.id).await;
    f.wait_for(waiting.id, TaskStatus::Finished, "run").await;

    let stderr = stderr(&server.stop().await);
    assert_eq!(f.prompts(), ["b", "a"]);
    assert_eq!(f.cwds()[1], gone.canonicalize().unwrap().to_str().unwrap());
    assert_eq!(
        count(&stderr, "task 1: started, target step 'run'"),
        1,
        "{stderr}"
    );
}

#[tokio::test]
async fn project_directory_that_is_a_file_postpones_task() {
    let f = Fixture::new("").await;
    let file = f.write("file", "");
    let project_id = f.add_project(file.to_str().unwrap()).await;
    let task = f
        .add_task(NewTask {
            project_id,
            target_step: Some("farewell".to_owned()),
            status: Some(TaskStatus::Active),
            ..NewTask::default()
        })
        .await;
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let postponed = f.wait_postponed(task.id, task.next_process_at).await;
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    let stderr = stderr(&server.stop().await);
    assert_postponed(&postponed, &task);
    assert_eq!(f.prompts(), [FAREWELL]);
    assert!(!stderr.contains("task 1:"), "{stderr}");
}

#[tokio::test]
async fn missing_variable_drafts_task_before_the_project_directory_is_checked() {
    let f = Fixture::new("").await;
    let gone = f.path("gone");
    let project_id = f.add_project(gone.to_str().unwrap()).await;
    let task = f
        .add_task(NewTask {
            project_id,
            target_step: Some("greeting".to_owned()),
            status: Some(TaskStatus::Active),
            ..NewTask::default()
        })
        .await;
    let server = f.spawn_with_interval(1, &[]);

    let drafted = f.wait_for(task.id, TaskStatus::Draft, "greeting").await;

    let stderr = stderr(&server.stop().await);
    assert!(!f.started());
    assert_eq!(drafted.next_process_at, task.next_process_at);
    assert!(
        stderr.contains("task 1: step 'greeting' finished: failed to render prompt: "),
        "{stderr}"
    );
}

#[tokio::test]
async fn tasks_due_later_are_not_picked() {
    let f = Fixture::new("").await;
    let later = f.task(Some("farewell"), None).await;
    let postponed = f
        .storage
        .postpone_task(later.id, Utc::now() + TimeDelta::seconds(300))
        .await
        .unwrap();
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let stderr = stderr(&server.stop().await);
    assert_eq!(f.get(later.id).await, postponed);
    assert_eq!(f.prompts(), [FAREWELL]);
    assert!(!stderr.contains("task 1:"), "{stderr}");
}

#[tokio::test]
async fn tasks_due_in_the_past_are_picked_oldest_first() {
    let f = Fixture::new("").await;
    f.workflow(&step("run", "{{ name }}"));
    let older = f.task(Some("run"), named("a", json!({}))).await;
    let newer = f.task(Some("run"), named("b", json!({}))).await;
    for (task, seconds) in [(&older, 10), (&newer, 100)] {
        f.storage
            .postpone_task(task.id, Utc::now() - TimeDelta::seconds(seconds))
            .await
            .unwrap();
    }
    let server = f.spawn_with_concurrency(1, 1, &[]);

    f.wait_for(older.id, TaskStatus::Finished, "run").await;
    f.wait_for(newer.id, TaskStatus::Finished, "run").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["a", "b"]);
}

#[tokio::test]
async fn postponed_task_does_not_take_a_concurrency_slot() {
    let f = Fixture::new(HOLD).await;
    f.workflow(&queued_step(r#"["{{ queue }}"]"#));
    let a = f
        .task(Some("run"), named("a", json!({"queue": "tests"})))
        .await;
    let b = f
        .task(Some("run"), named("b", json!({"queue": "tests"})))
        .await;
    let c = f
        .task(Some("run"), named("c", json!({"queue": "other"})))
        .await;
    let server = f.spawn_with_concurrency(1, 2, &[]);

    wait_until(|| started(&f, "a") && started(&f, "c")).await;
    let postponed = f.wait_postponed(b.id, b.next_process_at).await;
    assert_postponed(&postponed, &b);

    release(&f, "a");
    release(&f, "c");
    f.wait_for(a.id, TaskStatus::Finished, "run").await;
    f.wait_for(c.id, TaskStatus::Finished, "run").await;
    server.stop().await;
    assert!(!started(&f, "b"));
}

#[tokio::test]
async fn status_change_and_edits_keep_the_postponement() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let until = Utc::now() + TimeDelta::seconds(300);
    f.storage.postpone_task(task.id, until).await.unwrap();
    for status in [TaskStatus::Draft, TaskStatus::Active] {
        f.storage
            .update_task(TaskUpdate {
                id: task.id,
                status: Some(status),
                ..TaskUpdate::default()
            })
            .await
            .unwrap();
    }
    f.storage
        .set_task_property(TaskProperty {
            task_id: task.id,
            key: "note".parse().unwrap(),
            value: json!("edited"),
        })
        .await
        .unwrap();
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;

    server.stop().await;
    let stored = f.get(task.id).await;
    assert_eq!(stored.status, TaskStatus::Active);
    assert_eq!(stored.next_process_at.timestamp(), until.timestamp());
    assert_eq!(f.prompts(), [FAREWELL]);
}

#[tokio::test]
async fn restart_frees_queues_and_picks_postponed_tasks_when_due() {
    let f = Fixture::new(HOLD).await;
    f.workflow(&queued_step(r#"["tests"]"#));
    let a = f.task(Some("run"), named("a", json!({}))).await;
    let b = f.task(Some("run"), named("b", json!({}))).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| started(&f, "a")).await;
    f.wait_postponed(b.id, b.next_process_at).await;
    server.stop().await;
    let interrupted = f.get(a.id).await;
    assert_eq!(interrupted.status, TaskStatus::Active);
    assert_eq!(interrupted.next_process_at, a.next_process_at);

    release(&f, "a");
    release(&f, "b");
    let server = f.spawn_with_interval(1, &[]);
    let finished = f.wait_for(a.id, TaskStatus::Finished, "run").await;
    assert_eq!(finished.next_process_at, a.next_process_at);
    assert_eq!(f.get(b.id).await.status, TaskStatus::Active);
    f.make_ready(b.id).await;
    f.wait_for(b.id, TaskStatus::Finished, "run").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["a", "a", "b"]);
}

#[tokio::test]
async fn reload_with_invalid_queues_keeps_current_workflow() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(60, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    f.workflow(&format!(
        "{EXAMPLE}\n[[steps]]\nname = \"run_tests\"\nclaude.prompt = \"Run\"\nqueues = [\"\"]\n"
    ));
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let task = f.task(Some("farewell"), None).await;
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(f.get(task.id).await.status, TaskStatus::Active);
    assert_eq!(f.prompts(), [FAREWELL]);

    f.workflow(EXAMPLE);
    server.signal(libc::SIGUSR1);
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("step #3 'run_tests': queue #1 must contain a non-whitespace character"),
        "{stderr}"
    );
    assert_eq!(f.prompts(), [FAREWELL, FAREWELL]);
}

#[tokio::test]
async fn reloaded_queues_apply_to_steps_that_start_later() {
    let f = Fixture::new(HOLD).await;
    f.workflow(&queued_step(r#"["tests"]"#));
    let a = f.task(Some("run"), named("a", json!({}))).await;
    let b = f.task(Some("run"), named("b", json!({}))).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| started(&f, "a")).await;
    f.wait_postponed(b.id, b.next_process_at).await;

    f.workflow(&queued_step("[]"));
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    f.make_ready(b.id).await;
    wait_until(|| started(&f, "b")).await;
    let running = f.get(a.id).await;
    assert_eq!(running.status, TaskStatus::Active);
    assert_eq!(running.passed_steps, Vec::<String>::new());

    release(&f, "a");
    release(&f, "b");
    f.wait_for(a.id, TaskStatus::Finished, "run").await;
    f.wait_for(b.id, TaskStatus::Finished, "run").await;
    server.stop().await;
}

fn cmd_step(name: &str, cmd: &str) -> String {
    format!("[[steps]]\nname = \"{name}\"\n\n[steps.cmd]\ncmd = '''{cmd}'''\n\n")
}

fn install(f: &Fixture, name: &str, script: &str) {
    let path = f.write(&format!("bin/{name}"), &format!("#!/bin/sh\n{script}\n"));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn in_work(f: &Fixture, name: &str) -> bool {
    f.path("work").join(name).exists()
}

#[tokio::test]
async fn claude_step_takes_model_from_properties_and_effort_from_the_task() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "[properties]\nmodel = \"m\"\n\n{}",
        step("prd", "Write PRD")
    ));
    let task = f.task(Some("prd"), Some(json!({"effort": "low"}))).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "prd").await;

    server.stop().await;
    assert_eq!(
        f.runs(),
        ["-p --model m --effort low --permission-mode auto --output-format stream-json --verbose"]
    );
    assert_eq!(f.prompts(), ["Write PRD"]);
    assert_eq!(f.cwds(), [f.work_dir()]);
}

#[tokio::test]
async fn cmd_step_renders_properties_and_runs_in_project_directory() {
    let f = Fixture::new("").await;
    install(
        &f,
        "git",
        r#"printf '%s|%s\n' "$*" "$(pwd -P)" >> "${0%/*}/git_runs""#,
    );
    f.workflow(&cmd_step(
        "checkout",
        "git checkout {{ git.target_branch }}",
    ));
    let task = f
        .task(
            Some("checkout"),
            Some(json!({"git": {"target_branch": "dev"}})),
        )
        .await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "checkout").await;

    let stderr = stderr(&server.stop().await);
    assert_eq!(finished.passed_steps, ["checkout"]);
    assert_eq!(
        fs::read_to_string(f.path("bin/git_runs")).unwrap(),
        format!("checkout dev|{}\n", f.work_dir())
    );
    assert!(!f.started());
    assert!(
        stderr.contains("task 1: step 'checkout' finished: success"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: finished, now FINISHED: target step 'checkout' passed"),
        "{stderr}"
    );
    assert!(!stderr.contains("output"), "{stderr}");
}

#[tokio::test]
async fn missing_cmd_variable_drafts_task_without_running_the_command() {
    let f = Fixture::new("").await;
    f.workflow(&cmd_step("say", ": > ran; echo {{ missing }}"));
    let task = f.task(Some("say"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let drafted = f.wait_for(task.id, TaskStatus::Draft, "say").await;

    let stderr = stderr(&server.stop().await);
    assert_eq!(drafted.passed_steps, [] as [String; 0]);
    assert!(!in_work(&f, "ran"));
    assert!(
        stderr.contains("task 1: step 'say' finished: failed to render cmd: "),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: finished, now DRAFT: step 'say' failed"),
        "{stderr}"
    );
}

#[tokio::test]
async fn cmd_output_with_server_environment_is_printed_under_the_cmd_output_header() {
    let f = Fixture::new("").await;
    f.workflow(&cmd_step(
        "greet",
        r#"echo "Hello, \"$ENV_GREETING\"!"; echo oops >&2"#,
    ));
    let task = f.task(Some("greet"), None).await;
    let server = Server::start(
        f.command()
            .arg("run")
            .env("GARAGE_RUNNER_INTERVAL", "1")
            .env("ENV_GREETING", "World"),
    );

    f.wait_for(task.id, TaskStatus::Finished, "greet").await;

    let output = server.stop().await;
    assert_eq!(stdout(&output), "Hello, \"World\"!\n");
    assert_eq!(
        strip_timestamps(&stderr(&output)),
        concat!(
            "server started\n",
            "task 1: started, target step 'greet'\n",
            "task 1: step 'greet' started\n",
            "task 1: step 'greet' cmd output\n",
            "oops\n",
            "task 1: step 'greet' finished: success\n",
            "task 1: finished, now FINISHED: target step 'greet' passed\n",
        )
    );
}

#[tokio::test]
async fn cmd_runs_project_scripts_with_the_project_directory_as_working_directory() {
    let f = Fixture::new("").await;
    let script = f.write("work/scripts/greeting.sh", "#!/bin/sh\npwd -P\n");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    f.workflow(&cmd_step("greet", "./scripts/greeting.sh"));
    let task = f.task(Some("greet"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "greet").await;

    let output = server.stop().await;
    assert_eq!(stdout(&output), format!("{}\n", f.work_dir()));
}

#[tokio::test]
async fn cmd_gets_no_input() {
    let f = Fixture::new("").await;
    f.workflow(&cmd_step("read", "cat; echo done"));
    let task = f.task(Some("read"), None).await;
    let mut server = f.spawn_with_interval(1, &[]);
    server.type_keys(b"typed\n");

    f.wait_for(task.id, TaskStatus::Finished, "read").await;

    let output = server.stop().await;
    assert_eq!(stdout(&output), "done\n");
}

#[tokio::test]
async fn passed_cmd_dependency_keeps_task_active_and_continues_the_run() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"code\"\ndependencies = [\"prepare\"]\nclaude.prompt = \"Code\"\n",
        cmd_step("prepare", ": > prepared"),
    ));
    let task = f.task(Some("code"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    let running = f.get(task.id).await;
    assert_eq!(running.status, TaskStatus::Active);
    assert_eq!(running.passed_steps, ["prepare"]);
    f.write("bin/release", "");
    let finished = f.wait_for(task.id, TaskStatus::Finished, "code").await;

    let stderr = stderr(&server.stop().await);
    assert_eq!(finished.passed_steps, ["prepare", "code"]);
    assert!(in_work(&f, "prepared"));
    assert_eq!(f.prompts(), ["Code"]);
    assert_eq!(
        count(&stderr, "task 1: started, target step 'code'"),
        1,
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: step 'prepare' finished: success"),
        "{stderr}"
    );
}

#[tokio::test]
async fn failed_cmd_cancels_the_task_keeping_passed_steps() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"check\"\ndependencies = [\"prepare\"]\ncmd.cmd = \"exit 3\"\n",
        cmd_step("prepare", ":"),
    ));
    let task = f.task(Some("check"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let cancelled = f.wait_for(task.id, TaskStatus::Cancelled, "check").await;

    let stderr = stderr(&server.stop().await);
    assert_eq!(cancelled.passed_steps, ["prepare"]);
    assert!(
        stderr.contains("task 1: step 'check' finished: exit code 3"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: finished, now CANCELLED: step 'check' failed"),
        "{stderr}"
    );
}

#[tokio::test]
async fn unknown_command_cancels_the_task() {
    let f = Fixture::new("").await;
    f.workflow(&cmd_step("run", "no-such-garage-command"));
    let task = f.task(Some("run"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Cancelled, "run").await;

    let output = server.stop().await;
    let stderr = stderr(&output);
    assert!(
        stderr.contains("task 1: step 'run' finished: exit code 127"),
        "{stderr}"
    );
    assert!(stderr.contains("no-such-garage-command"), "{stderr}");
}

#[tokio::test]
async fn cmd_killed_by_an_outside_signal_keeps_the_task_and_postpones_it() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"die\"\ndependencies = [\"prepare\"]\ncmd.cmd = \"kill -KILL $$\"\n",
        cmd_step("prepare", ":"),
    ));
    let task = f.task(Some("die"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let postponed = f.wait_postponed(task.id, task.next_process_at).await;

    let stderr = stderr(&server.stop().await);
    assert_eq!(postponed.status, TaskStatus::Active);
    assert_eq!(postponed.passed_steps, ["prepare"]);
    assert_eq!(count(&stderr, "task 1: step 'die' started"), 1, "{stderr}");
    assert!(
        stderr.contains(&format!(
            "task 1: step 'die' finished: signal {}",
            libc::SIGKILL
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: stopped, still ACTIVE: step 'die' killed by a signal, postponed"),
        "{stderr}"
    );
}

#[tokio::test]
async fn cmd_step_ignores_task_overrides_and_git_worktree() {
    let f = Fixture::new("").await;
    f.workflow(&cmd_step("run", ": > ran"));
    let properties = json!({
        "model": " ",
        "effort": "extreme",
        "git_worktree": "-x",
        "run": {"model": 5, "effort": "HIGH"},
    });
    let task = f.task(Some("run"), Some(properties)).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "run").await;

    server.stop().await;
    assert_eq!(finished.passed_steps, ["run"]);
    assert!(in_work(&f, "ran"));
}

#[tokio::test]
async fn cmd_step_with_missing_project_directory_is_postponed() {
    let f = Fixture::new("").await;
    f.workflow(&cmd_step("run", ": > ran"));
    let gone = f.path("gone");
    let project_id = f.add_project(gone.to_str().unwrap()).await;
    let waiting = task_in(&f, project_id, None).await;
    let server = f.spawn_with_interval(1, &[]);

    let postponed = f.wait_postponed(waiting.id, waiting.next_process_at).await;
    assert_postponed(&postponed, &waiting);
    fs::create_dir(&gone).unwrap();
    f.make_ready(waiting.id).await;
    f.wait_for(waiting.id, TaskStatus::Finished, "run").await;

    let stderr = stderr(&server.stop().await);
    assert!(gone.join("ran").exists());
    assert_eq!(count(&stderr, "task 1: step 'run' started"), 1, "{stderr}");
}

#[tokio::test]
async fn cmd_step_with_a_busy_queue_is_postponed() {
    let f = Fixture::new("").await;
    f.workflow(
        "[[steps]]\nname = \"run\"\nqueues = [\"tests\"]\n\n[steps.cmd]\ncmd = ''': > started_{{ name }}; while [ ! -e release_{{ name }} ]; do sleep 0.05; done'''\n",
    );
    let a = f.task(Some("run"), named("a", json!({}))).await;
    let b = f.task(Some("run"), named("b", json!({}))).await;
    let server = f.spawn_with_interval(1, &[]);

    wait_until(|| in_work(&f, "started_a")).await;
    let postponed = f.wait_postponed(b.id, b.next_process_at).await;
    assert_postponed(&postponed, &b);
    assert!(!in_work(&f, "started_b"));

    f.write("work/release_a", "");
    f.wait_for(a.id, TaskStatus::Finished, "run").await;
    f.write("work/release_b", "");
    f.make_ready(b.id).await;
    f.wait_for(b.id, TaskStatus::Finished, "run").await;

    server.stop().await;
}

#[tokio::test]
async fn cmd_step_takes_a_concurrency_slot() {
    let f = Fixture::new("").await;
    f.workflow(&cmd_step(
        "run",
        ": > started_{{ name }}; while [ ! -e release ]; do sleep 0.05; done",
    ));
    let a = f.task(Some("run"), named("a", json!({}))).await;
    let b = f.task(Some("run"), named("b", json!({}))).await;
    let server = f.spawn_with_concurrency(1, 1, &[]);

    wait_until(|| in_work(&f, "started_a")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!in_work(&f, "started_b"));
    f.write("work/release", "");
    f.wait_for(a.id, TaskStatus::Finished, "run").await;
    f.wait_for(b.id, TaskStatus::Finished, "run").await;

    server.stop().await;
}

#[tokio::test]
async fn interrupt_stops_running_cmd_and_keeps_task_active() {
    let f = Fixture::new("").await;
    f.workflow(&cmd_step("wait", ": > ready; exec sleep 60"));
    let task = f.task(Some("wait"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| in_work(&f, "ready")).await;

    let signalled = Instant::now();
    server.signal(libc::SIGINT);
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(signalled.elapsed() < Duration::from_secs(10));
    let stderr = stderr(&output);
    assert!(
        stderr.contains("task 1: step 'wait' finished: interrupted"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: stopped, still ACTIVE: step 'wait' interrupted"),
        "{stderr}"
    );
    let kept = f.get(task.id).await;
    assert_eq!(kept.status, TaskStatus::Active);
    assert!(kept.passed_steps.is_empty(), "{:?}", kept.passed_steps);
    assert_eq!(kept.next_process_at, task.next_process_at);
}

#[tokio::test]
async fn double_esc_waits_for_running_cmd_and_saves_its_result() {
    let f = Fixture::new("").await;
    f.workflow(&cmd_step("wait", ": > ready; exec sleep 2"));
    let task = f.task(Some("wait"), None).await;
    let mut server = f.spawn_with_interval(1, &[]);
    wait_until(|| in_work(&f, "ready")).await;

    server.type_keys(ESC);
    server.type_keys(ESC);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(server.is_running());
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(stderr.contains(WAITING), "{stderr}");
    assert!(
        stderr.contains("task 1: step 'wait' finished: success"),
        "{stderr}"
    );
    let finished = f.get(task.id).await;
    assert_eq!(finished.status, TaskStatus::Finished);
    assert_eq!(finished.passed_steps, ["wait"]);
}

#[tokio::test]
async fn draft_set_during_cmd_run_discards_the_result() {
    let f = Fixture::new("").await;
    f.workflow(&cmd_step(
        "wait",
        ": > ready; while [ ! -e release ]; do sleep 0.05; done",
    ));
    let task = f.task(Some("wait"), None).await;
    let mut server = f.spawn_with_interval(1, &[]);
    wait_until(|| in_work(&f, "ready")).await;

    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            status: Some(TaskStatus::Draft),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
    server.type_keys(ESC);
    server.type_keys(ESC);
    f.write("work/release", "");
    let output = server.finish().await;

    let stderr = stderr(&output);
    assert!(
        stderr.contains("task 1: step 'wait' finished: success"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: finished, now DRAFT: status changed during step 'wait'"),
        "{stderr}"
    );
    let drafted = f.get(task.id).await;
    assert_eq!(drafted.status, TaskStatus::Draft);
    assert!(
        drafted.passed_steps.is_empty(),
        "{:?}",
        drafted.passed_steps
    );
}

#[tokio::test]
async fn reload_with_old_schema_keeps_current_workflow() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    f.workflow("[[steps]]\nname = \"farewell\"\nprompt = \"Changed\"\n");
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let task = f.task(Some("farewell"), None).await;
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(stderr.contains("unknown field `prompt`"), "{stderr}");
    assert!(!stderr.contains("loaded"), "{stderr}");
    assert_eq!(f.prompts(), [FAREWELL, FAREWELL]);
}

const DEVELOPMENT: &str = r#"[[steps]]
name = "prd"

[steps.claude]
prompt = "prd"

[[steps]]
name = "implement_prd"
dependencies = ["prd"]

[steps.claude]
prompt = "implement"

[[steps]]
name = "verify_quality"
dependencies = ["implement_prd"]

[steps.cmd]
cmd = "echo verify >> ../bin/prompts"

[[steps]]
name = "fast_development"
dependencies = ["prd", "implement_prd", "verify_quality"]
"#;

const DEVELOPMENT_STEPS: [&str; 3] = ["prd", "implement_prd", "verify_quality"];

async fn passed_task(f: &Fixture, project_id: i64, passed_steps: &[&str]) -> Task {
    let task = f
        .add_task(NewTask {
            project_id,
            target_step: Some("fast_development".to_owned()),
            status: Some(TaskStatus::Active),
            ..NewTask::default()
        })
        .await;
    f.storage
        .update_task(TaskUpdate {
            id: task.id,
            passed_steps: Some(passed_steps.iter().map(|&step| step.to_owned()).collect()),
            ..TaskUpdate::default()
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn grouping_target_runs_its_dependencies_in_order_then_finishes() {
    let f = Fixture::new("").await;
    f.workflow(DEVELOPMENT);
    let task = f.task(Some("fast_development"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f
        .wait_for(task.id, TaskStatus::Finished, "fast_development")
        .await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(f.prompts(), ["prd", "implement", "verify"]);
    assert_eq!(
        finished.passed_steps,
        ["prd", "implement_prd", "verify_quality", "fast_development"]
    );
    assert!(
        stderr.ends_with(concat!(
            "task 1: step 'verify_quality' started\n",
            "task 1: step 'verify_quality' finished: success\n",
            "task 1: step 'fast_development' started\n",
            "task 1: step 'fast_development' finished: success\n",
            "task 1: finished, now FINISHED: target step 'fast_development' passed\n",
        )),
        "{stderr}"
    );
    assert_eq!(
        count(&stderr, "task 1: started, target step 'fast_development'"),
        1,
        "{stderr}"
    );
}

#[tokio::test]
async fn grouping_target_with_passed_dependencies_finishes_without_starting_a_process() {
    let f = Fixture::new("").await;
    f.workflow(DEVELOPMENT);
    let task = passed_task(&f, f.project_id, &DEVELOPMENT_STEPS).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f
        .wait_for(task.id, TaskStatus::Finished, "fast_development")
        .await;

    let output = server.stop().await;
    assert!(!f.started());
    assert_eq!(f.prompts(), [] as [String; 0]);
    assert_eq!(stdout(&output), "");
    assert_eq!(
        finished.passed_steps,
        ["prd", "implement_prd", "verify_quality", "fast_development"]
    );
    assert_eq!(
        strip_timestamps(&stderr(&output)),
        concat!(
            "server started\n",
            "task 1: started, target step 'fast_development'\n",
            "task 1: step 'fast_development' started\n",
            "task 1: step 'fast_development' finished: success\n",
            "task 1: finished, now FINISHED: target step 'fast_development' passed\n",
        )
    );
}

#[tokio::test]
async fn grouping_step_completes_without_project_directory() {
    let f = Fixture::new("").await;
    f.workflow(DEVELOPMENT);
    let gone = f.path("gone");
    let project_id = f.add_project(gone.to_str().unwrap()).await;
    let task = passed_task(&f, project_id, &DEVELOPMENT_STEPS).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f
        .wait_for(task.id, TaskStatus::Finished, "fast_development")
        .await;

    server.stop().await;
    assert_eq!(finished.next_process_at, task.next_process_at);
    assert!(!gone.exists());
}

#[tokio::test]
async fn grouping_dependency_passes_and_the_next_step_continues_the_run() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"group\"\ndependencies = [\"a\"]\n\n{}",
        step("a", "A"),
        "[[steps]]\nname = \"b\"\ndependencies = [\"group\"]\nclaude.prompt = \"B\"\n",
    ));
    let task = f.task(Some("b"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "b").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(f.prompts(), ["A", "B"]);
    assert_eq!(finished.passed_steps, ["a", "group", "b"]);
    assert_eq!(
        stderr,
        concat!(
            "server started\n",
            "task 1: started, target step 'b'\n",
            "task 1: step 'a' started\n",
            "task 1: step 'a' finished: success\n",
            "task 1: step 'group' started\n",
            "task 1: step 'group' finished: success\n",
            "task 1: step 'b' started\n",
            "task 1: step 'b' finished: success\n",
            "task 1: finished, now FINISHED: target step 'b' passed\n",
        )
    );
}

#[tokio::test]
async fn grouping_step_with_queues_takes_no_lock() {
    let f = Fixture::new(HOLD).await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"group\"\nqueues = [\"tests\"]\n",
        queued_step(r#"["tests"]"#)
    ));
    let holder = f.task(Some("run"), named("a", json!({}))).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| started(&f, "a")).await;

    let group = f.task(Some("group"), None).await;
    let finished = f.wait_for(group.id, TaskStatus::Finished, "group").await;
    assert_eq!(finished.next_process_at, group.next_process_at);
    release(&f, "a");
    f.wait_for(holder.id, TaskStatus::Finished, "run").await;

    server.stop().await;
}
