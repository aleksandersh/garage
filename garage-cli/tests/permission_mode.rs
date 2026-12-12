mod support;

use std::time::Duration;

use garage_common::TaskStatus;
use serde_json::json;
use support::{Fixture, fails, is_running, stderr, wait_until};

const WAIT_FOR_RELEASE: &str =
    r#"touch "$dir/ready"; while [ ! -e "$dir/release" ]; do sleep 0.05; done"#;
const FAREWELL: &str = "OK, bye!";

fn args(mode: &str) -> String {
    format!(
        "-p --model claude-opus-5-5 --effort xhigh --permission-mode {mode} --output-format stream-json --verbose"
    )
}

fn step(name: &str, prompt: &str, mode: Option<&str>) -> String {
    let mode = mode.map_or_else(String::new, |mode| {
        format!("claude.permission_mode = \"{mode}\"\n")
    });
    format!("[[steps]]\nname = \"{name}\"\nclaude.prompt = \"{prompt}\"\n{mode}\n")
}

#[tokio::test]
async fn step_without_permission_mode_runs_in_auto() {
    let f = Fixture::new("").await;
    f.workflow(&step("code", "Code", None));
    let task = f.task(Some("code"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "code").await;

    server.stop().await;
    assert_eq!(f.runs(), [args("auto")]);
}

#[tokio::test]
async fn each_step_runs_with_its_own_permission_mode() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"b\"\nclaude.prompt = \"b\"\ndependencies = [\"a\"]\n",
        step("a", "a", Some("plan")),
    ));
    let task = f.task(Some("b"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "b").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["a", "b"]);
    assert_eq!(f.runs(), [args("plan"), args("auto")]);
    assert_eq!(finished.passed_steps, ["a", "b"]);
}

#[tokio::test]
async fn permission_modes_unknown_to_garage_are_passed_unchanged() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"edit\"\nclaude.prompt = \"edit\"\nclaude.permission_mode = \"acceptEdits\"\ndependencies = [\"future\"]\n",
        step("future", "future", Some("someFutureMode")),
    ));
    let task = f.task(Some("edit"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "edit").await;

    server.stop().await;
    assert_eq!(f.runs(), [args("someFutureMode"), args("acceptEdits")]);
}

#[tokio::test]
async fn hook_runs_with_the_permission_mode_of_its_own_step() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "[[steps]]\nname = \"review\"\nbefore = [\"draft\"]\nclaude.prompt = \"review\"\n\n{}",
        step("draft", "draft", Some("acceptEdits")),
    ));
    let task = f.task(Some("review"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "review").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["draft", "review"]);
    assert_eq!(f.runs(), [args("acceptEdits"), args("auto")]);
    assert_eq!(finished.passed_steps, ["review"]);
}

#[tokio::test]
async fn invalid_permission_modes_exit_with_1_naming_the_step() {
    let f = Fixture::new("").await;
    let task = f.task(Some("farewell"), None).await;
    let cases = [
        (
            "empty.toml",
            step("code", "Code", Some("")),
            "error: workflow file 'empty.toml' is invalid:\n  step #1 'code': permission_mode must contain a non-whitespace character\n",
        ),
        (
            "blank.toml",
            step("code", "Code", Some("   ")),
            "error: workflow file 'blank.toml' is invalid:\n  step #1 'code': permission_mode must contain a non-whitespace character\n",
        ),
        (
            "number.toml",
            "[[steps]]\nname = \"code\"\nclaude.prompt = \"Code\"\nclaude.permission_mode = 1\n"
                .to_owned(),
            "error: workflow file 'number.toml' is invalid:\n  step #1 'code': permission_mode must be a string, got integer\n",
        ),
        (
            "together.toml",
            format!(
                "{}[[steps]]\nname = \"check\"\nclaude.prompt = \"Check\"\nclaude.effort = \"extreme\"\ndependencies = [\"nowhere\"]\n",
                step("code", "Code", Some(" ")),
            ),
            "error: workflow file 'together.toml' is invalid:\n  step #1 'code': permission_mode must contain a non-whitespace character\n  step #2 'check': invalid effort 'extreme': expected one of low, medium, high, xhigh, max\n  step #2 'check': dependency 'nowhere' does not match any step name\n",
        ),
    ];

    for (name, workflow, expected) in cases {
        f.write(name, &workflow);

        let stderr = fails(&f.run(&["--workflow", name]).await, 1);

        assert!(stderr.starts_with(expected), "{name}: {stderr}");
    }
    assert!(!f.started());
    assert_eq!(f.get(task.id).await, task);
}

#[tokio::test]
async fn permission_mode_outside_the_claude_block_is_an_unknown_key() {
    let f = Fixture::new("").await;
    let cases = [
        (
            "step_level.toml",
            "[[steps]]\nname = \"code\"\nclaude.prompt = \"Code\"\npermission_mode = \"plan\"\n",
        ),
        (
            "cmd_block.toml",
            "[[steps]]\nname = \"code\"\ncmd.cmd = \"echo\"\ncmd.permission_mode = \"plan\"\n",
        ),
    ];

    for (name, workflow) in cases {
        f.write(name, workflow);

        let stderr = fails(&f.run(&["--workflow", name]).await, 1);

        assert!(
            stderr.starts_with(&format!("error: cannot parse workflow file '{name}'")),
            "{name}: {stderr}"
        );
        assert!(
            stderr.contains("unknown field `permission_mode`"),
            "{name}: {stderr}"
        );
    }
    assert!(!f.started());
}

#[tokio::test]
async fn permission_mode_rejected_by_claude_cancels_the_task() {
    let f = Fixture::new(r#"case "$*" in *"--permission-mode bogus "*) exit 1;; esac"#).await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"code\"\nclaude.prompt = \"code\"\ndependencies = [\"prd\"]\n",
        step("prd", "prd", Some("bogus")),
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
    assert_eq!(f.runs(), [args("bogus")]);
    assert_eq!(cancelled.passed_steps, Vec::<String>::new());
}

#[tokio::test]
async fn hook_permission_mode_rejected_by_claude_cancels_the_task() {
    let f = Fixture::new(r#"case "$*" in *"--permission-mode bogus "*) exit 1;; esac"#).await;
    f.workflow(&format!(
        "[[steps]]\nname = \"review\"\nbefore = [\"draft\"]\nclaude.prompt = \"review\"\n\n{}",
        step("draft", "draft", Some("bogus")),
    ));
    let task = f.task(Some("review"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    let cancelled = f.wait_for(task.id, TaskStatus::Cancelled, "review").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("task 1: hook 'draft' of step 'review' finished: exit code 1"),
        "{stderr}"
    );
    assert!(
        stderr.contains("task 1: finished, now CANCELLED: hook 'draft' of step 'review' failed"),
        "{stderr}"
    );
    assert_eq!(f.runs(), [args("bogus")]);
    assert_eq!(cancelled.passed_steps, Vec::<String>::new());
}

#[tokio::test]
async fn task_properties_do_not_change_the_permission_mode() {
    let f = Fixture::new("").await;
    f.workflow(&step("prd", "prd {{ permission_mode }}", None));
    let properties = json!({"permission_mode": "plan", "prd": {"permission_mode": "plan"}});
    let task = f.task(Some("prd"), Some(properties.clone())).await;
    let server = f.spawn_with_interval(1, &[]);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "prd").await;

    server.stop().await;
    assert_eq!(f.runs(), [args("auto")]);
    assert_eq!(f.prompts(), ["prd plan"]);
    assert_eq!(finished.properties, Some(properties));
}

#[tokio::test]
async fn default_property_permission_mode_is_only_a_template_variable() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "[properties]\npermission_mode = \"plan\"\n\n{}",
        step("prd", "mode {{ permission_mode }}", None),
    ));
    let task = f.task(Some("prd"), None).await;
    let server = f.spawn_with_interval(1, &[]);

    f.wait_for(task.id, TaskStatus::Finished, "prd").await;

    server.stop().await;
    assert_eq!(f.runs(), [args("auto")]);
    assert_eq!(f.prompts(), ["mode plan"]);
}

#[tokio::test]
async fn reloaded_permission_mode_applies_only_to_later_picks() {
    let f = Fixture::new(WAIT_FOR_RELEASE).await;
    let pipeline = |mode: &str| {
        format!(
            "{}[[steps]]\nname = \"farewell\"\nclaude.prompt = \"Bye\"\nclaude.permission_mode = \"{mode}\"\ndependencies = [\"greeting\"]\n",
            step("greeting", "Hello", Some(mode)),
        )
    };
    f.workflow(&pipeline("plan"));
    let task = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    wait_until(|| f.stub_has("ready")).await;

    f.workflow(&pipeline("acceptEdits"));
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
    assert_eq!(f.runs(), [args("plan"), args("acceptEdits")]);
    assert_eq!(finished.passed_steps, ["greeting", "farewell"]);
}

#[tokio::test]
async fn reload_with_blank_permission_mode_keeps_current_workflow() {
    let f = Fixture::new("").await;
    let sentinel = f.task(Some("farewell"), None).await;
    let server = f.spawn_with_interval(1, &[]);
    f.wait_for(sentinel.id, TaskStatus::Finished, "farewell")
        .await;

    f.workflow(concat!(
        "[[steps]]\nname = \"farewell\"\nclaude.prompt = \"Reloaded\"\n",
        "claude.permission_mode = \"plan\"\n\n",
        "[[steps]]\nname = \"plan\"\nclaude.prompt = \"Plan\"\nclaude.permission_mode = \"  \"\n",
    ));
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let task = f.task(Some("farewell"), None).await;
    f.wait_for(task.id, TaskStatus::Finished, "farewell").await;

    let stderr = stderr(&server.stop().await);
    assert!(
        stderr.contains("step #2 'plan': permission_mode must contain a non-whitespace character"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("workflow 'garage_workflow.toml' loaded"),
        "{stderr}"
    );
    assert_eq!(f.prompts(), [FAREWELL, FAREWELL]);
    assert_eq!(f.runs(), [args("auto"), args("auto")]);
}
