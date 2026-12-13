mod support;

use std::fs;
use std::time::Duration;

use garage_common::{Task, TaskStatus};
use serde_json::{Value, json};
use support::{ESC, Fixture, Server, assert_postponed, stderr, strip_timestamps, wait_until};

const CODEX: &str = r#"dir=${0%/*}
trap 'exit 1' INT TERM
printf '%s\n' "$*" >> "$dir/codex_runs"
prompt=$(cat)
printf '%s\n' "$prompt" >> "$dir/codex_prompts"
pwd -P >> "$dir/codex_cwds"
env > "$dir/codex_env"
while [ $# -gt 0 ]; do
  if [ "$1" = "--output-schema" ]; then cat "$2" > "$dir/codex_schema"; fi
  shift
done
events="$dir/codex_events_$prompt"
[ -f "$events" ] || events="$dir/codex_events"
[ -f "$events" ] && cat "$events"
[ -f "$dir/codex_stderr_$prompt" ] && cat "$dir/codex_stderr_$prompt" >&2
touch "$dir/codex_started_$prompt"
if [ -f "$dir/codex_hold_$prompt" ]; then
  while [ ! -e "$dir/codex_release_$prompt" ]; do sleep 0.05; done
fi
code=0
[ -f "$dir/codex_exit_$prompt" ] && code=$(cat "$dir/codex_exit_$prompt")
exit "$code""#;

const BASE_ARGS: &str =
    r#"exec --json --skip-git-repo-check --sandbox workspace-write -c approval_policy="never""#;

async fn fixture(claude: &str) -> Fixture {
    let f = Fixture::new(claude).await;
    f.install("codex", CODEX);
    f
}

fn spawn(f: &Fixture, concurrency: usize) -> Server {
    Server::start(
        f.command()
            .arg("run")
            .env("GARAGE_RUNNER_INTERVAL", "1")
            .env("GARAGE_RUNNER_CONCURRENCY", concurrency.to_string()),
    )
}

async fn run_to(f: &Fixture, tasks: &[(&Task, TaskStatus)]) -> (Vec<Task>, String) {
    let server = spawn(f, 1);
    let mut done = Vec::new();
    for (task, status) in tasks {
        let target = task.target_step.clone().unwrap();
        done.push(f.wait_for(task.id, *status, &target).await);
    }
    let output = server.stop().await;
    (done, strip_timestamps(&stderr(&output)))
}

fn lines(f: &Fixture, name: &str) -> Vec<String> {
    fs::read_to_string(f.path("bin").join(name))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn codex_runs(f: &Fixture) -> Vec<String> {
    lines(f, "codex_runs")
}

fn events(events: &[Value]) -> String {
    events.iter().fold(String::new(), |mut text, event| {
        text.push_str(&event.to_string());
        text.push('\n');
        text
    })
}

fn message(text: &str) -> Value {
    json!({"type": "item.completed", "item": {"id": "item_9", "type": "agent_message", "text": text}})
}

fn codex_says(f: &Fixture, prompt: &str, final_message: &str) {
    f.write(
        &format!("bin/codex_events_{prompt}"),
        &events(&[
            json!({"type": "thread.started", "thread_id": "t1"}),
            json!({"type": "turn.started"}),
            message(final_message),
            json!({"type": "turn.completed", "usage": {"input_tokens": 1, "output_tokens": 1}}),
        ]),
    );
}

fn assert_has(text: &str, needle: &str) {
    assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
}

fn codex_step(name: &str, extra: &str) -> String {
    format!("[[steps]]\nname = \"{name}\"\n{extra}codex.prompt = \"{name}\"\n\n")
}

fn claude_step(name: &str, extra: &str) -> String {
    format!("[[steps]]\nname = \"{name}\"\n{extra}claude.prompt = \"{name}\"\n\n")
}

fn claude_args(model: &str, effort: &str) -> String {
    format!(
        "-p --model {model} --effort {effort} --permission-mode auto --output-format stream-json --verbose"
    )
}

#[tokio::test]
async fn codex_step_runs_codex_exec_on_the_stored_login_without_the_api_key() {
    let f = fixture("").await;
    f.workflow("[[steps]]\nname = \"implement\"\ncodex.prompt = \"Implement {{ prd_path }}\"\n");
    let task = f
        .task(Some("implement"), Some(json!({"prd_path": "prd.md"})))
        .await;
    let server = Server::start(
        f.command()
            .arg("run")
            .env("GARAGE_RUNNER_INTERVAL", "1")
            .env("CODEX_API_KEY", "sk-secret")
            .env("GARAGE_CODEX_TEST", "kept as is"),
    );

    let done = f.wait_for(task.id, TaskStatus::Finished, "implement").await;

    let log = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(done.passed_steps, ["implement"]);
    assert_eq!(codex_runs(&f), [format!("{BASE_ARGS} -")]);
    assert!(!codex_runs(&f)[0].contains("--worktree"));
    assert_eq!(lines(&f, "codex_prompts"), ["Implement prd.md"]);
    assert_eq!(lines(&f, "codex_cwds"), [f.work_dir()]);
    assert!(!f.path("work/.git").exists());
    let env = lines(&f, "codex_env");
    assert!(
        !env.iter().any(|line| line.starts_with("CODEX_API_KEY=")),
        "{env:?}"
    );
    assert!(
        env.contains(&"GARAGE_CODEX_TEST=kept as is".to_owned()),
        "{env:?}"
    );
    assert!(!f.started());
    assert_has(
        &log,
        "task 1: started, target step 'implement'\ntask 1: step 'implement' started\ntask 1: step 'implement' finished: success\ntask 1: finished, now FINISHED: target step 'implement' passed\n",
    );
}

#[tokio::test]
async fn codex_and_claude_settings_resolve_from_properties_step_and_task() {
    let f = fixture("").await;
    f.workflow(&format!(
        "[properties]\nclaude.model = \"claude-opus-5-5\"\nclaude.effort = \"high\"\ncodex.model = \"m1\"\ncodex.effort = \"high\"\n\n{}{}{}",
        claude_step("review", ""),
        "[[steps]]\nname = \"implement\"\ncodex.prompt = \"implement\"\ncodex.model = \"s1\"\ncodex.effort = \"Max\"\ncodex.sandbox = \"some-future-mode\"\n\n",
        codex_step("plain", ""),
    ));
    let review = f.task(Some("review"), None).await;
    let implement = f
        .task(
            Some("implement"),
            Some(json!({"implement": {"codex": {"model": "m2"}}})),
        )
        .await;
    let plain = f
        .task(Some("plain"), Some(json!({"codex": {"effort": "low"}})))
        .await;
    let defaults = f.task(Some("plain"), None).await;

    run_to(
        &f,
        &[
            (&review, TaskStatus::Finished),
            (&implement, TaskStatus::Finished),
            (&plain, TaskStatus::Finished),
            (&defaults, TaskStatus::Finished),
        ],
    )
    .await;

    assert_eq!(f.runs(), [claude_args("claude-opus-5-5", "high")]);
    assert_eq!(
        codex_runs(&f),
        [
            r#"exec --json --skip-git-repo-check --sandbox some-future-mode -c approval_policy="never" --model m2 -c model_reasoning_effort="Max" -"#.to_owned(),
            format!(r#"{BASE_ARGS} --model m1 -c model_reasoning_effort="low" -"#),
            format!(r#"{BASE_ARGS} --model m1 -c model_reasoning_effort="high" -"#),
        ]
    );
}

#[tokio::test]
async fn executor_defaults_in_tables_apply_only_to_their_executor() {
    let f = fixture("").await;
    f.workflow(&format!(
        "[properties.claude]\nmodel = \"claude-opus-5-5\"\neffort = \"high\"\n\n{}{}",
        claude_step("review", ""),
        codex_step("implement", ""),
    ));
    let review = f.task(Some("review"), None).await;
    let overridden = f
        .task(
            Some("review"),
            Some(json!({"claude": {"model": "t1", "effort": "low"}})),
        )
        .await;
    let implement = f
        .task(
            Some("implement"),
            Some(json!({"claude": {"model": "t1", "effort": "low"}, "implement": {"claude": {"model": "x"}}})),
        )
        .await;

    run_to(
        &f,
        &[
            (&review, TaskStatus::Finished),
            (&overridden, TaskStatus::Finished),
            (&implement, TaskStatus::Finished),
        ],
    )
    .await;

    assert_eq!(
        f.runs(),
        [
            claude_args("claude-opus-5-5", "high"),
            claude_args("t1", "low")
        ]
    );
    assert_eq!(codex_runs(&f), [format!("{BASE_ARGS} -")]);
}

#[tokio::test]
async fn free_text_efforts_are_passed_to_claude_unchanged() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}{}",
        claude_step("review", "claude.effort = \"Max\"\n"),
        claude_step("plain", ""),
    ));
    let review = f.task(Some("review"), None).await;
    let plain = f
        .task(Some("plain"), Some(json!({"claude": {"effort": "turbo"}})))
        .await;

    run_to(
        &f,
        &[
            (&review, TaskStatus::Finished),
            (&plain, TaskStatus::Finished),
        ],
    )
    .await;

    assert_eq!(
        f.runs(),
        [
            claude_args("claude-opus-5-5", "Max"),
            claude_args("claude-opus-5-5", "turbo")
        ]
    );
}

#[tokio::test]
async fn settings_rejected_by_claude_cancel_the_task_for_a_step_and_a_hook() {
    let f = fixture(
        r#"case "$*" in *"--effort turbo "*) echo "error: unknown effort 'turbo'" >&2; exit 1;; esac"#,
    )
    .await;
    f.workflow(&format!(
        "{}{}{}",
        claude_step("prepare", ""),
        claude_step(
            "review",
            "dependencies = [\"prepare\"]\nclaude.effort = \"turbo\"\n"
        ),
        codex_step("checked", "after = [\"review\"]\n"),
    ));
    let step = f.task(Some("review"), None).await;
    let hook = f.task(Some("checked"), None).await;

    let (done, log) = run_to(
        &f,
        &[
            (&step, TaskStatus::Cancelled),
            (&hook, TaskStatus::Cancelled),
        ],
    )
    .await;

    assert_eq!(done[0].passed_steps, ["prepare"]);
    assert!(done[1].passed_steps.is_empty(), "{:?}", done[1]);
    assert_has(
        &log,
        "task 1: step 'review' claude stderr: error: unknown effort 'turbo'\n",
    );
    assert_has(
        &log,
        "task 1: step 'review' finished: exit code 1\ntask 1: finished, now CANCELLED: step 'review' failed\n",
    );
    assert_has(
        &log,
        "task 2: hook 'review' of step 'checked' finished: exit code 1\ntask 2: finished, now CANCELLED: hook 'review' of step 'checked' failed\n",
    );
}

#[tokio::test]
async fn settings_rejected_by_codex_cancel_the_task_for_a_step_and_a_hook() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}{}{}",
        claude_step("review", ""),
        codex_step(
            "implement",
            "dependencies = [\"review\"]\ncodex.model = \"m9\"\n"
        ),
        claude_step("checked", "after = [\"implement\"]\n"),
    ));
    f.write(
        "bin/codex_stderr_implement",
        "Error: model 'm9' is not supported\n",
    );
    f.write("bin/codex_exit_implement", "1");
    let step = f.task(Some("implement"), None).await;
    let hook = f.task(Some("checked"), None).await;

    let (done, log) = run_to(
        &f,
        &[
            (&step, TaskStatus::Cancelled),
            (&hook, TaskStatus::Cancelled),
        ],
    )
    .await;

    assert_eq!(done[0].passed_steps, ["review"]);
    assert!(done[1].passed_steps.is_empty(), "{:?}", done[1]);
    assert_has(
        &log,
        "task 1: step 'implement' codex stderr: Error: model 'm9' is not supported\n",
    );
    assert_has(
        &log,
        "task 1: step 'implement' finished: exit code 1\ntask 1: finished, now CANCELLED: step 'implement' failed\n",
    );
    assert_has(
        &log,
        "task 2: hook 'implement' of step 'checked' codex stderr: Error: model 'm9' is not supported\n",
    );
    assert_has(
        &log,
        "task 2: finished, now CANCELLED: hook 'implement' of step 'checked' failed\n",
    );
}

#[tokio::test]
async fn failed_codex_turn_is_logged_and_cancels_the_task() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}{}",
        claude_step("review", ""),
        codex_step("implement", "dependencies = [\"review\"]\n"),
    ));
    f.write(
        "bin/codex_events",
        &events(&[
            json!({"type": "turn.started"}),
            json!({"type": "error", "message": "Reconnecting... 1/5"}),
            json!({"type": "turn.failed", "error": {"message": "The 'm9' model is not supported."}}),
        ]),
    );
    let task = f.task(Some("implement"), None).await;

    let (done, log) = run_to(&f, &[(&task, TaskStatus::Cancelled)]).await;

    assert_eq!(done[0].passed_steps, ["review"]);
    assert_has(
        &log,
        "task 1: step 'implement' codex error: Reconnecting... 1/5\n",
    );
    assert_has(
        &log,
        "task 1: step 'implement' codex error: The 'm9' model is not supported.\ntask 1: step 'implement' finished: turn failed: The 'm9' model is not supported.\ntask 1: finished, now CANCELLED: step 'implement' failed\n",
    );
}

#[tokio::test]
async fn codex_progress_is_logged_naming_the_task_and_the_step() {
    let f = fixture("").await;
    f.workflow(&codex_step("implement", ""));
    f.write(
        "bin/codex_events",
        &events(&[
            json!({"type": "thread.started", "thread_id": "t1"}),
            json!({"type": "item.started", "item": {"id": "item_1", "type": "command_execution", "command": "bash -lc ls", "aggregated_output": "", "status": "in_progress"}}),
            json!({"type": "item.completed", "item": {"id": "item_1", "type": "command_execution", "command": "bash -lc ls", "aggregated_output": "a.rs", "exit_code": 0, "status": "completed"}}),
            json!({"type": "item.completed", "item": {"id": "item_2", "type": "reasoning", "text": "hidden"}}),
            json!({"type": "item.completed", "item": {"id": "item_3", "type": "error", "message": "patch rejected"}}),
            message("Implemented it.\nAll tests pass."),
            json!({"type": "turn.completed", "usage": {}}),
        ]),
    );
    f.write("bin/codex_stderr_implement", "warning: slow\n");
    let task = f.task(Some("implement"), None).await;

    let (_, log) = run_to(&f, &[(&task, TaskStatus::Finished)]).await;

    assert_has(
        &log,
        "task 1: step 'implement' started\ntask 1: step 'implement' codex tool: command_execution {\"command\":\"bash -lc ls\"}\n",
    );
    assert_has(
        &log,
        "task 1: step 'implement' codex error: patch rejected\ntask 1: step 'implement' codex: Implemented it.\ntask 1: step 'implement' codex: All tests pass.\n",
    );
    assert_has(
        &log,
        "task 1: step 'implement' codex stderr: warning: slow\n",
    );
    assert!(!log.contains("hidden"), "{log}");
    assert!(!log.contains("a.rs"), "{log}");
}

#[tokio::test]
async fn codex_runs_in_the_target_worktree_and_needs_claude_worktree_paths_to_exist() {
    let f = fixture("").await;
    f.workflow(&codex_step("implement", ""));
    fs::create_dir(f.path("wt-7")).unwrap();
    let wt = format!("{}/wt-7", f.root());
    let claude_worktree = format!("{}/.claude/worktrees/x", f.work_dir());
    let existing = f
        .task(
            Some("implement"),
            Some(json!({"git": {"target_worktree": wt}})),
        )
        .await;
    let missing = f
        .task(
            Some("implement"),
            Some(json!({"git": {"target_worktree": "./.claude/worktrees/x"}})),
        )
        .await;

    let (_, log) = run_to(
        &f,
        &[
            (&existing, TaskStatus::Finished),
            (&missing, TaskStatus::Cancelled),
        ],
    )
    .await;

    assert_eq!(lines(&f, "codex_cwds"), [wt]);
    assert_eq!(codex_runs(&f), [format!("{BASE_ARGS} -")]);
    assert_has(
        &log,
        &format!(
            "task 2: step 'implement' finished: git.target_worktree '{claude_worktree}' does not exist\ntask 2: finished, now CANCELLED: step 'implement' failed\n"
        ),
    );
}

#[tokio::test]
async fn missing_codex_binary_cancels_the_task_keeping_passed_steps() {
    let f = Fixture::new("").await;
    f.workflow(&format!(
        "{}{}",
        claude_step("review", ""),
        codex_step("implement", "dependencies = [\"review\"]\n"),
    ));
    let task = f.task(Some("implement"), None).await;
    let server = Server::start(
        f.command()
            .arg("run")
            .env("GARAGE_RUNNER_INTERVAL", "1")
            .env("PATH", f.path("bin")),
    );

    let done = f
        .wait_for(task.id, TaskStatus::Cancelled, "implement")
        .await;

    let log = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(done.passed_steps, ["review"]);
    assert_has(
        &log,
        "task 1: step 'implement' finished: failed to start codex: ",
    );
}

#[tokio::test]
async fn codex_output_object_is_read_from_the_final_message() {
    let f = fixture("").await;
    f.workflow(
        "[[steps]]\nname = \"implement\"\noutput_properties = [\"commit_sha\"]\ncodex.prompt = \"{{ case }}\"\n",
    );
    codex_says(
        &f,
        "ok",
        r#"{"result": "success", "summary": "Committed.", "properties": {"commit_sha": "abc"}}"#,
    );
    codex_says(
        &f,
        "nosummary",
        r#"{"result": "success", "properties": {"commit_sha": "abc"}}"#,
    );
    codex_says(&f, "text", "Committed abc.");
    codex_says(
        &f,
        "failed",
        r#"{"result": "failed", "summary": "Tests fail.", "properties": {"commit_sha": "abc"}}"#,
    );
    let ok = f.task(Some("implement"), Some(json!({"case": "ok"}))).await;
    let nosummary = f
        .task(Some("implement"), Some(json!({"case": "nosummary"})))
        .await;
    let text = f
        .task(Some("implement"), Some(json!({"case": "text"})))
        .await;
    let failed = f
        .task(Some("implement"), Some(json!({"case": "failed"})))
        .await;

    let (done, log) = run_to(
        &f,
        &[
            (&ok, TaskStatus::Finished),
            (&nosummary, TaskStatus::Cancelled),
            (&text, TaskStatus::Cancelled),
            (&failed, TaskStatus::Cancelled),
        ],
    )
    .await;

    assert_eq!(
        done[0].properties,
        Some(json!({"case": "ok", "commit_sha": "abc"}))
    );
    for task in &done[1..] {
        assert!(task.passed_steps.is_empty(), "{task:?}");
        assert!(
            !task
                .properties
                .as_ref()
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("commit_sha"),
            "{task:?}"
        );
    }
    assert_has(
        &log,
        "task 1: step 'implement' summary: Committed.\ntask 1: step 'implement' finished: success\n",
    );
    assert_has(
        &log,
        "task 2: step 'implement' finished: invalid output: 'summary' is required\ntask 2: finished, now CANCELLED: step 'implement' failed\n",
    );
    assert_has(
        &log,
        "task 3: step 'implement' finished: invalid output: final message is not one JSON object: ",
    );
    assert_has(
        &log,
        "task 4: step 'implement' summary: Tests fail.\ntask 4: step 'implement' finished: failed result\ntask 4: finished, now CANCELLED: step 'implement' failed\n",
    );
    for run in codex_runs(&f) {
        assert!(run.contains(" --output-schema "), "{run}");
    }
}

#[tokio::test]
async fn codex_gets_a_strict_output_schema() {
    let f = fixture("").await;
    f.workflow(
        "[[steps]]\nname = \"implement\"\noutput_properties = [\"commit_sha\"]\ncodex.prompt = \"implement\"\n",
    );
    codex_says(
        &f,
        "implement",
        r#"{"result": "success", "summary": "Done", "properties": {"commit_sha": "abc"}}"#,
    );
    let task = f.task(Some("implement"), None).await;

    run_to(&f, &[(&task, TaskStatus::Finished)]).await;

    let schema: Value =
        serde_json::from_str(&fs::read_to_string(f.path("bin/codex_schema")).unwrap()).unwrap();
    assert_eq!(
        schema["required"],
        json!(["result", "summary", "properties"])
    );
    assert_eq!(schema["additionalProperties"], json!(false));
    let properties = &schema["properties"]["properties"];
    assert_eq!(properties["required"], json!(["commit_sha"]));
    assert_eq!(properties["additionalProperties"], json!(false));
    assert_eq!(
        properties["properties"]["commit_sha"],
        json!({"type": "string"})
    );
    let run = &codex_runs(&f)[0];
    assert!(
        run.starts_with(&format!("{BASE_ARGS} --output-schema /")) && run.ends_with(".json -"),
        "{run}"
    );
}

#[tokio::test]
async fn cancel_event_leaves_a_running_codex_step_active() {
    let f = fixture("").await;
    f.workflow(&codex_step("implement", ""));
    f.write("bin/codex_hold_implement", "");
    let task = f.task(Some("implement"), None).await;
    let server = spawn(&f, 1);
    wait_until(|| f.stub_has("codex_started_implement")).await;

    let log = strip_timestamps(&stderr(&server.stop().await));

    let kept = f.get(task.id).await;
    assert_eq!(kept.status, TaskStatus::Active);
    assert!(kept.passed_steps.is_empty(), "{kept:?}");
    assert_has(
        &log,
        "task 1: step 'implement' finished: interrupted\ntask 1: stopped, still ACTIVE: step 'implement' interrupted\n",
    );
}

#[tokio::test]
async fn graceful_stop_lets_a_codex_step_finish_and_saves_its_properties() {
    let f = fixture("").await;
    f.workflow(
        "[[steps]]\nname = \"implement\"\noutput_properties = [\"commit_sha\"]\ncodex.prompt = \"implement\"\n",
    );
    codex_says(
        &f,
        "implement",
        r#"{"result": "success", "summary": "Done", "properties": {"commit_sha": "abc"}}"#,
    );
    f.write("bin/codex_hold_implement", "");
    let task = f.task(Some("implement"), None).await;
    let mut server = spawn(&f, 1);
    wait_until(|| f.stub_has("codex_started_implement")).await;

    server.type_keys(ESC);
    server.type_keys(ESC);
    f.write("bin/codex_release_implement", "");
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let done = f.get(task.id).await;
    assert_eq!(done.status, TaskStatus::Finished);
    assert_eq!(done.properties, Some(json!({"commit_sha": "abc"})));
}

#[tokio::test]
async fn codex_after_hook_runs_with_codex_and_its_failure_cancels_the_task() {
    let f = fixture("").await;
    f.workflow(
        "[[steps]]\nname = \"review\"\nafter = [\"fix\"]\nclaude.prompt = \"review\"\n\n[[steps]]\nname = \"fix\"\ncodex.prompt = \"fix-{{ case }}\"\n",
    );
    f.write("bin/codex_exit_fix-bad", "2");
    let good = f.task(Some("review"), Some(json!({"case": "good"}))).await;
    let bad = f.task(Some("review"), Some(json!({"case": "bad"}))).await;

    let (done, log) = run_to(
        &f,
        &[(&good, TaskStatus::Finished), (&bad, TaskStatus::Cancelled)],
    )
    .await;

    assert_eq!(done[0].passed_steps, ["review"]);
    assert!(done[1].passed_steps.is_empty(), "{:?}", done[1]);
    assert_eq!(lines(&f, "codex_prompts"), ["fix-good", "fix-bad"]);
    assert_has(
        &log,
        "task 2: hook 'fix' of step 'review' finished: exit code 2\ntask 2: finished, now CANCELLED: hook 'fix' of step 'review' failed\n",
    );
}

#[tokio::test]
async fn codex_step_with_a_false_condition_is_skipped_without_starting_codex() {
    let f = fixture("").await;
    f.workflow(&codex_step(
        "implement",
        "when = [\"run == 'yes'\"]\nqueues = [\"code\"]\n",
    ));
    let task = f.task(Some("implement"), Some(json!({"run": "no"}))).await;

    let (done, log) = run_to(&f, &[(&task, TaskStatus::Finished)]).await;

    assert_eq!(done[0].passed_steps, ["implement"]);
    assert_eq!(codex_runs(&f), Vec::<String>::new());
    assert_has(
        &log,
        "task 1: step 'implement' skipped: condition 'run == 'yes'' is false\n",
    );
}

#[tokio::test]
async fn codex_steps_sharing_a_queue_never_run_together() {
    let f = fixture("").await;
    f.workflow(
        "[[steps]]\nname = \"implement\"\nqueues = [\"code\"]\ncodex.prompt = \"{{ name }}\"\n",
    );
    f.write("bin/codex_hold_a", "");
    let a = f.task(Some("implement"), Some(json!({"name": "a"}))).await;
    let b = f.task(Some("implement"), Some(json!({"name": "b"}))).await;
    let server = spawn(&f, 2);
    wait_until(|| f.stub_has("codex_started_a")).await;

    let postponed = f.wait_postponed(b.id, b.next_process_at).await;
    assert_postponed(&postponed, &b);
    assert!(!f.stub_has("codex_started_b"));
    f.write("bin/codex_release_a", "");
    f.wait_for(a.id, TaskStatus::Finished, "implement").await;
    f.make_ready(b.id).await;
    f.wait_for(b.id, TaskStatus::Finished, "implement").await;

    server.stop().await;
    assert_eq!(lines(&f, "codex_prompts"), ["a", "b"]);
}

#[tokio::test]
async fn reload_with_an_invalid_codex_step_keeps_the_current_workflow() {
    let f = fixture("").await;
    let workflow = |sandbox: &str| {
        format!(
            "[[steps]]\nname = \"implement\"\ncodex.prompt = \"implement\"\ncodex.sandbox = \"{sandbox}\"\n"
        )
    };
    f.workflow(&workflow("read-only"));
    let server = spawn(&f, 1);
    tokio::time::sleep(Duration::from_millis(300)).await;

    f.workflow(&format!("{}codex.effort = 2\n", workflow(" ")));
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let task = f.task(Some("implement"), None).await;
    f.wait_for(task.id, TaskStatus::Finished, "implement").await;

    let log = strip_timestamps(&stderr(&server.stop().await));
    assert_has(
        &log,
        "step #1 'implement': sandbox must contain a non-whitespace character\n",
    );
    assert_has(
        &log,
        "step #1 'implement': effort must be a string, got integer\n",
    );
    assert!(
        !log.contains("workflow 'garage_workflow.toml' loaded"),
        "{log}"
    );
    assert_eq!(
        codex_runs(&f),
        [r#"exec --json --skip-git-repo-check --sandbox read-only -c approval_policy="never" -"#]
    );
}

#[tokio::test]
async fn flat_settings_stored_before_the_new_schema_cancel_agent_steps_only() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}{}{}{}",
        claude_step("review", ""),
        codex_step("implement", ""),
        "[[steps]]\nname = \"test\"\ncmd.cmd = \": > tested\"\n\n",
        claude_step("checked", "before = [\"review\"]\n"),
    ));
    let cases = [
        (
            "review",
            json!({"model": "x"}),
            "step 'review' finished: 'model' is no longer supported, use 'claude.model'",
            "step 'review' failed",
        ),
        (
            "review",
            json!({"review": {"model": "x"}}),
            "step 'review' finished: 'review.model' is no longer supported, use 'review.claude.model'",
            "step 'review' failed",
        ),
        (
            "implement",
            json!({"implement": {"effort": "low"}}),
            "step 'implement' finished: 'implement.effort' is no longer supported, use 'implement.codex.effort'",
            "step 'implement' failed",
        ),
        (
            "checked",
            json!({"effort": "low"}),
            "hook 'review' of step 'checked' finished: 'effort' is no longer supported, use 'claude.effort'",
            "hook 'review' of step 'checked' failed",
        ),
    ];
    let mut tasks = Vec::new();
    for (target, properties, _, _) in &cases {
        let task = f.task(Some(target), None).await;
        f.store_properties(task.id, properties).await;
        tasks.push(task);
    }
    let test = f.task(Some("test"), None).await;
    f.store_properties(test.id, &json!({"model": "x", "test": {"effort": 1}}))
        .await;

    let mut expected: Vec<(&Task, TaskStatus)> = tasks
        .iter()
        .map(|task| (task, TaskStatus::Cancelled))
        .collect();
    expected.push((&test, TaskStatus::Finished));
    let (done, log) = run_to(&f, &expected).await;

    assert!(!f.started());
    assert_eq!(codex_runs(&f), Vec::<String>::new());
    assert!(f.path("work/tested").exists());
    for ((task, (_, properties, finished, failed)), done) in tasks.iter().zip(&cases).zip(&done) {
        let id = task.id;
        assert_has(&log, &format!("task {id}: {finished}\n"));
        assert_has(
            &log,
            &format!("task {id}: finished, now CANCELLED: {failed}\n"),
        );
        assert_eq!(done.properties.as_ref(), Some(properties));
    }
}

#[tokio::test]
async fn executor_settings_are_not_template_variables() {
    let f = fixture("").await;
    f.workflow(&format!(
        "[properties]\ncodex.model = \"m1\"\n\n{}{}",
        "[[steps]]\nname = \"implement\"\ncodex.prompt = \"{{ codex.model }}\"\n\n",
        "[[steps]]\nname = \"review\"\nclaude.prompt = \"{{ review.notes }}\"\n\n",
    ));
    let implement = f.task(Some("implement"), Some(json!({}))).await;
    let review = f
        .task(
            Some("review"),
            Some(json!({"claude": {"model": "t1"}, "review": {"claude": {"effort": "max"}, "notes": "n"}})),
        )
        .await;

    let (_, log) = run_to(
        &f,
        &[
            (&implement, TaskStatus::Draft),
            (&review, TaskStatus::Finished),
        ],
    )
    .await;

    assert_eq!(codex_runs(&f), Vec::<String>::new());
    assert_eq!(f.prompts(), ["n"]);
    assert_eq!(f.runs(), [claude_args("t1", "max")]);
    assert_has(
        &log,
        "task 1: step 'implement' finished: failed to render prompt: ",
    );
}
