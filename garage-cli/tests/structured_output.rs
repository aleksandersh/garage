mod support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use chrono::{DateTime, TimeDelta};
use garage_common::{Task, TaskStatus, TaskUpdate};
use serde_json::{Value, json};
use support::{ESC, Fixture, Server, sqlite_url, stderr, stdout, strip_timestamps, wait_until};

const STUB: &str = r#"trap 'exit 130' INT
printf '%s\n' "$prompt" >> "$dir/order"
events="$dir/events_$prompt"
[ -f "$events" ] || events="$dir/events"
[ -f "$events" ] && cat "$events"
touch "$dir/started_$prompt"
if [ -f "$dir/hold_$prompt" ]; then
  while [ ! -e "$dir/release_$prompt" ]; do sleep 0.05; done
fi
[ -f "$dir/final_$prompt" ] && cat "$dir/final_$prompt"
code=0
[ -f "$dir/exit_$prompt" ] && code=$(cat "$dir/exit_$prompt")
exit "$code""#;

async fn fixture() -> Fixture {
    let f = Fixture::new(STUB).await;
    symlink(env!("CARGO_BIN_EXE_garage"), f.path("bin/garage")).unwrap();
    f
}

fn spawn(f: &Fixture) -> Server {
    Server::start(
        f.command()
            .arg("run")
            .env("GARAGE_DB_URL", sqlite_url(&f.path("garage.db")))
            .env("GARAGE_RUNNER_INTERVAL", "1"),
    )
}

fn assistant(text: &str, tool: &str, input: &Value) -> Value {
    json!({
        "type": "assistant",
        "message": {"content": [
            {"type": "text", "text": text},
            {"type": "tool_use", "id": "toolu_1", "name": tool, "input": input},
        ]},
    })
}

fn result_event(structured_output: Option<Value>) -> Value {
    let mut event = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "result": "Done.",
    });
    if let Some(structured_output) = structured_output {
        event["structured_output"] = structured_output;
    }
    event
}

fn stream(events: &[Value]) -> String {
    let mut text = json!({"type": "system", "subtype": "init"}).to_string();
    text.push('\n');
    for event in events {
        text.push_str(&event.to_string());
        text.push('\n');
    }
    text
}

fn claude_returns(f: &Fixture, prompt: &str, structured_output: Option<Value>) {
    f.write(
        &format!("bin/events_{prompt}"),
        &stream(&[
            assistant("Working on it.", "Bash", &json!({"command": "ls"})),
            result_event(structured_output),
        ]),
    );
}

fn order(f: &Fixture) -> Vec<String> {
    fs::read_to_string(f.path("bin/order"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn assert_has(text: &str, needle: &str) {
    assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
}

fn cmd_step(name: &str, outputs: &str, cmd: &str) -> String {
    format!(
        "[[steps]]\nname = \"{name}\"\noutput_properties = {outputs}\n\n[steps.cmd]\ncmd = '''\n{cmd}\n'''\n\n"
    )
}

fn claude_step(name: &str, outputs: &str) -> String {
    format!(
        "[[steps]]\nname = \"{name}\"\noutput_properties = {outputs}\nclaude.prompt = \"{name}\"\n\n"
    )
}

async fn run_to(f: &Fixture, task: &Task, status: TaskStatus) -> (Task, String) {
    let server = spawn(f);
    let target = task.target_step.clone().unwrap();
    let done = f.wait_for(task.id, status, &target).await;
    let output = server.stop().await;
    (done, strip_timestamps(&stderr(&output)))
}

fn schema_arg(run: &str) -> Value {
    let (_, schema) = run
        .split_once("--json-schema ")
        .unwrap_or_else(|| panic!("no --json-schema in {run}"));
    serde_json::from_str(schema).unwrap()
}

#[tokio::test]
async fn claude_step_without_output_properties_streams_and_passes_by_exit_code() {
    let f = fixture().await;
    f.workflow("[[steps]]\nname = \"ok\"\nclaude.prompt = \"ok\"\n\n[[steps]]\nname = \"bad\"\nclaude.prompt = \"bad\"\n");
    f.write("bin/exit_bad", "3");
    let ok = f.task(Some("ok"), None).await;
    let bad = f.task(Some("bad"), None).await;
    let server = spawn(&f);

    f.wait_for(ok.id, TaskStatus::Finished, "ok").await;
    let cancelled = f.wait_for(bad.id, TaskStatus::Cancelled, "bad").await;

    server.stop().await;
    for run in f.runs() {
        assert!(
            run.contains("--output-format stream-json --verbose"),
            "{run}"
        );
        assert!(!run.contains("--json-schema"), "{run}");
    }
    assert_eq!(cancelled.passed_steps, Vec::<String>::new());
}

#[tokio::test]
async fn claude_step_gets_a_json_schema_of_its_output_properties() {
    let f = fixture().await;
    f.workflow(
        "[[steps]]\nname = \"resolve\"\n\n[[steps.output_properties]]\nname = \"git_target_branch\"\ndescription = \"Branch the pull request is merged into\"\n\n[steps.claude]\nprompt = \"resolve\"\n",
    );
    claude_returns(
        &f,
        "resolve",
        Some(
            json!({"result": "success", "summary": "s", "properties": {"git_target_branch": "main"}}),
        ),
    );
    let task = f.task(Some("resolve"), None).await;

    run_to(&f, &task, TaskStatus::Finished).await;

    let runs = f.runs();
    assert_eq!(runs.len(), 1);
    assert!(
        runs[0].starts_with(
            "-p --model claude-opus-5-5 --effort xhigh --permission-mode auto --output-format stream-json --verbose --json-schema "
        ),
        "{}",
        runs[0]
    );
    let schema = schema_arg(&runs[0]);
    assert_eq!(schema["required"], json!(["result", "summary"]));
    assert_eq!(
        schema["properties"]["result"]["enum"],
        json!(["success", "failed"])
    );
    assert_eq!(schema["properties"]["summary"]["type"], json!("string"));
    let properties = &schema["properties"]["properties"];
    assert_eq!(properties["required"], json!(["git_target_branch"]));
    assert_eq!(properties["additionalProperties"], json!(false));
    assert_eq!(
        properties["properties"],
        json!({"git_target_branch": {
            "type": "string",
            "description": "Branch the pull request is merged into",
        }})
    );
}

#[tokio::test]
async fn claude_success_saves_properties_and_logs_the_summary() {
    let f = fixture().await;
    f.workflow(&claude_step("resolve", r#"["git_target_branch"]"#));
    claude_returns(
        &f,
        "resolve",
        Some(json!({
            "result": "success",
            "summary": "The pull request targets release/1.2.",
            "properties": {"git_target_branch": "release/1.2"},
        })),
    );
    let task = f.task(Some("resolve"), Some(json!({"a": 1}))).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Finished).await;

    assert_eq!(
        done.properties,
        Some(json!({"a": 1, "git_target_branch": "release/1.2"}))
    );
    assert_eq!(done.passed_steps, ["resolve"]);
    assert_has(
        &log,
        concat!(
            "task 1: step 'resolve' summary\n",
            "\n",
            "The pull request targets release/1.2.\n",
            "\n",
            "task 1: step 'resolve' finished: success\n",
            "task 1: finished, now FINISHED: target step 'resolve' passed\n",
        ),
    );
}

#[tokio::test]
async fn claude_without_structured_output_fails_although_it_exits_with_zero() {
    let f = fixture().await;
    f.workflow(&claude_step("resolve", r#"["git_target_branch"]"#));
    claude_returns(&f, "resolve", None);
    let task = f.task(Some("resolve"), None).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Cancelled).await;

    assert_eq!(done.properties, None);
    assert_eq!(done.passed_steps, Vec::<String>::new());
    assert_has(
        &log,
        concat!(
            "task 1: step 'resolve' finished: invalid output: no structured output in the final result event\n",
            "task 1: finished, now CANCELLED: step 'resolve' failed\n",
        ),
    );
}

#[tokio::test]
async fn claude_failed_result_logs_the_summary_and_cancels_the_task() {
    let f = fixture().await;
    f.workflow(&claude_step("resolve", r#"["git_target_branch"]"#));
    claude_returns(
        &f,
        "resolve",
        Some(json!({"result": "failed", "summary": "The pull request does not exist."})),
    );
    let task = f.task(Some("resolve"), None).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Cancelled).await;

    assert_eq!(done.properties, None);
    assert_has(
        &log,
        concat!(
            "task 1: step 'resolve' summary\n",
            "\n",
            "The pull request does not exist.\n",
            "\n",
            "task 1: step 'resolve' finished: failed result\n",
            "task 1: finished, now CANCELLED: step 'resolve' failed\n",
        ),
    );
}

#[tokio::test]
async fn claude_output_that_does_not_match_the_declaration_cancels_the_task() {
    let f = fixture().await;
    f.workflow(&claude_step(
        "review",
        r#"[{ name = "review.has_issues", type = "boolean" }]"#,
    ));
    claude_returns(
        &f,
        "review",
        Some(
            json!({"result": "success", "summary": "s", "properties": {"review": {"has_issues": "true"}}}),
        ),
    );
    let task = f.task(Some("review"), None).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Cancelled).await;

    assert_eq!(done.properties, None);
    assert_has(
        &log,
        "task 1: step 'review' finished: invalid output: property 'review.has_issues' must be a boolean, got a string\n",
    );
}

#[tokio::test]
async fn cmd_step_without_output_properties_does_not_parse_stdout() {
    let f = fixture().await;
    f.workflow("[[steps]]\nname = \"say\"\ncmd.cmd = \"echo not json; echo '{'\"\n");
    let task = f.task(Some("say"), None).await;

    let server = spawn(&f);
    f.wait_for(task.id, TaskStatus::Finished, "say").await;

    let output = server.stop().await;
    assert_eq!(stdout(&output), "not json\n{\n");
}

#[tokio::test]
async fn cmd_success_saves_properties_without_a_summary() {
    let f = fixture().await;
    f.workflow(&cmd_step(
        "resolve_target_branch",
        r#"["git_target_branch"]"#,
        r#"set -e
branch=main
printf '{"result":"success","properties":{"git_target_branch":"%s"}}\n' "$branch""#,
    ));
    let task = f.task(Some("resolve_target_branch"), None).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Finished).await;

    assert_eq!(done.properties, Some(json!({"git_target_branch": "main"})));
    assert_eq!(done.passed_steps, ["resolve_target_branch"]);
    assert!(!log.contains("' summary"), "{log}");
}

#[tokio::test]
async fn cmd_failing_after_printing_a_valid_object_saves_nothing() {
    let f = fixture().await;
    f.workflow(&cmd_step(
        "resolve",
        r#"["git_target_branch"]"#,
        r#"echo '{"result":"success","summary":"s","properties":{"git_target_branch":"main"}}'; exit 1"#,
    ));
    let task = f.task(Some("resolve"), None).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Cancelled).await;

    assert_eq!(done.properties, None);
    assert_has(&log, "task 1: step 'resolve' finished: exit code 1\n");
    assert!(!log.contains("' summary"), "{log}");
}

#[tokio::test]
async fn cmd_object_surrounded_by_whitespace_is_parsed() {
    let f = fixture().await;
    f.workflow(&cmd_step(
        "resolve",
        r#"["git_target_branch"]"#,
        r#"printf '\n\n  \n{"result":"success","properties":{"git_target_branch":"main"}}\n   '"#,
    ));
    let task = f.task(Some("resolve"), None).await;

    let (done, _) = run_to(&f, &task, TaskStatus::Finished).await;

    assert_eq!(done.properties, Some(json!({"git_target_branch": "main"})));
}

#[tokio::test]
async fn cmd_stdout_that_is_not_one_object_cancels_the_task() {
    let f = fixture().await;
    let object = r#"{"result":"success","properties":{"x":"main"}}"#;
    let cases = [
        ("empty", "true".to_owned()),
        ("text", "echo not json".to_owned()),
        ("array", format!("echo '[{object}]'")),
        ("two", format!("echo '{object}'; echo '{object}'")),
        ("logged", format!("echo checking out; echo '{object}'")),
    ];
    let workflow: String = cases
        .iter()
        .map(|(name, cmd)| cmd_step(name, r#"["x"]"#, cmd))
        .collect();
    f.workflow(&workflow);
    let mut tasks = Vec::new();
    for (name, _) in &cases {
        tasks.push(f.task(Some(name), None).await);
    }

    let server = spawn(&f);
    for (task, (name, _)) in tasks.iter().zip(&cases) {
        let done = f.wait_for(task.id, TaskStatus::Cancelled, name).await;
        assert_eq!(done.properties, None, "{name}");
        assert_eq!(done.passed_steps, Vec::<String>::new(), "{name}");
    }

    let log = strip_timestamps(&stderr(&server.stop().await));
    for (task, (name, _)) in tasks.iter().zip(&cases) {
        assert!(
            log.contains(&format!(
                "task {}: step '{name}' finished: invalid output: ",
                task.id
            )),
            "{name}: {log}"
        );
    }
}

#[tokio::test]
async fn cmd_logs_on_stderr_and_object_on_stdout_are_printed_under_the_header() {
    let f = fixture().await;
    let object =
        r#"{"result":"success","summary":"Resolved.","properties":{"git_target_branch":"main"}}"#;
    f.workflow(&cmd_step(
        "resolve",
        r#"["git_target_branch"]"#,
        &format!("echo resolving >&2\necho '{object}'"),
    ));
    let task = f.task(Some("resolve"), None).await;

    let server = spawn(&f);
    let done = f.wait_for(task.id, TaskStatus::Finished, "resolve").await;

    let output = server.stop().await;
    assert_eq!(done.properties, Some(json!({"git_target_branch": "main"})));
    assert_eq!(stdout(&output), format!("{object}\n"));
    assert_has(
        &strip_timestamps(&stderr(&output)),
        concat!(
            "task 1: step 'resolve' cmd output\n",
            "resolving\n",
            "task 1: step 'resolve' summary\n",
            "\n",
            "Resolved.\n",
            "\n",
            "task 1: step 'resolve' finished: success\n",
        ),
    );
}

#[tokio::test]
async fn output_that_does_not_match_the_declaration_saves_nothing() {
    let f = fixture().await;
    let outputs = r#"[{ name = "review.has_issues", type = "boolean" }, "prd_path"]"#;
    let cases = [
        (
            "missing",
            r#"{"result":"success","properties":{"review":{"has_issues":true}}}"#,
            "property 'prd_path' is missing",
        ),
        (
            "undeclared",
            r#"{"result":"success","properties":{"review":{"has_issues":true},"prd_path":"p","extra":1}}"#,
            "property 'extra' is not declared",
        ),
        (
            "string_boolean",
            r#"{"result":"success","properties":{"review":{"has_issues":"true"},"prd_path":"p"}}"#,
            "property 'review.has_issues' must be a boolean, got a string",
        ),
    ];
    let workflow: String = cases
        .iter()
        .map(|(name, object, _)| cmd_step(name, outputs, &format!("echo '{object}'")))
        .collect();
    f.workflow(&workflow);
    let mut tasks = Vec::new();
    for (name, _, _) in &cases {
        tasks.push(f.task(Some(name), Some(json!({"a": 1}))).await);
    }

    let server = spawn(&f);
    for (task, (name, _, _)) in tasks.iter().zip(&cases) {
        let done = f.wait_for(task.id, TaskStatus::Cancelled, name).await;
        assert_eq!(done.properties, Some(json!({"a": 1})), "{name}");
    }

    let log = strip_timestamps(&stderr(&server.stop().await));
    for (task, (name, _, error)) in tasks.iter().zip(&cases) {
        assert_has(
            &log,
            &format!(
                "task {}: step '{name}' finished: invalid output: {error}\n",
                task.id
            ),
        );
    }
}

#[tokio::test]
async fn numbers_are_stored_as_returned_and_strings_are_rejected() {
    let f = fixture().await;
    let outputs = r#"[{ name = "count", type = "number" }]"#;
    let cases = [("int", "3"), ("float", "2.5"), ("text", r#""3""#)];
    let workflow: String = cases
        .iter()
        .map(|(name, value)| {
            cmd_step(
                name,
                outputs,
                &format!(r#"echo '{{"result":"success","properties":{{"count":{value}}}}}'"#),
            )
        })
        .collect();
    f.workflow(&workflow);
    let int = f.task(Some("int"), None).await;
    let float = f.task(Some("float"), None).await;
    let text = f.task(Some("text"), None).await;

    let server = spawn(&f);
    let int = f.wait_for(int.id, TaskStatus::Finished, "int").await;
    let float = f.wait_for(float.id, TaskStatus::Finished, "float").await;
    let text = f.wait_for(text.id, TaskStatus::Cancelled, "text").await;
    server.stop().await;

    assert_eq!(int.properties, Some(json!({"count": 3})));
    assert_eq!(int.properties.unwrap().to_string(), r#"{"count":3}"#);
    assert_eq!(float.properties.unwrap().to_string(), r#"{"count":2.5}"#);
    assert_eq!(text.properties, None);
}

#[tokio::test]
async fn failed_result_with_valid_properties_saves_nothing() {
    let f = fixture().await;
    f.workflow(&cmd_step(
        "resolve",
        r#"["git_target_branch"]"#,
        r#"echo '{"result":"failed","summary":"No branch.","properties":{"git_target_branch":"main"}}'"#,
    ));
    let task = f.task(Some("resolve"), None).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Cancelled).await;

    assert_eq!(done.properties, None);
    assert_has(
        &log,
        "task 1: step 'resolve' summary\n\nNo branch.\n\ntask 1: step 'resolve' finished: failed result\n",
    );
}

const RETURN_HAS_ISSUES: &str =
    r#"echo '{"result":"success","properties":{"review":{"has_issues":true}}}'"#;

#[tokio::test]
async fn returned_properties_merge_into_the_task_like_set_property() {
    let f = fixture().await;
    f.workflow(&format!(
        "{}{}",
        cmd_step(
            "review",
            r#"[{ name = "review.has_issues", type = "boolean" }]"#,
            RETURN_HAS_ISSUES
        ),
        cmd_step(
            "prd",
            r#"["prd_path"]"#,
            r#"echo '{"result":"success","properties":{"prd_path":"/p/prd.md"}}'"#
        ),
    ));
    let merged = f
        .task(
            Some("review"),
            Some(json!({"review": {"notes": "x"}, "a": 1})),
        )
        .await;
    let flat = f
        .task(Some("review"), Some(json!({"review.has_issues": "old"})))
        .await;
    let empty = f.task(Some("prd"), None).await;

    let server = spawn(&f);
    let merged = f.wait_for(merged.id, TaskStatus::Finished, "review").await;
    let flat = f.wait_for(flat.id, TaskStatus::Finished, "review").await;
    let empty = f.wait_for(empty.id, TaskStatus::Finished, "prd").await;
    server.stop().await;

    assert_eq!(
        merged.properties,
        Some(json!({"review": {"notes": "x", "has_issues": true}, "a": 1}))
    );
    assert_eq!(
        flat.properties,
        Some(json!({"review.has_issues": "old", "review": {"has_issues": true}}))
    );
    assert_eq!(empty.properties, Some(json!({"prd_path": "/p/prd.md"})));
}

#[tokio::test]
async fn properties_that_cannot_be_saved_cancel_the_task() {
    let f = fixture().await;
    f.workflow(&cmd_step(
        "review",
        r#"[{ name = "review.has_issues", type = "boolean" }]"#,
        RETURN_HAS_ISSUES,
    ));
    let task = f.task(Some("review"), Some(json!({"review": "x"}))).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Cancelled).await;

    assert_eq!(done.properties, Some(json!({"review": "x"})));
    assert_eq!(done.passed_steps, Vec::<String>::new());
    assert_has(
        &log,
        concat!(
            "task 1: step 'review' finished: failed to save properties: property 'review' is not a JSON object\n",
            "task 1: finished, now CANCELLED: step 'review' failed\n",
        ),
    );
    assert!(!log.contains("finished: success"), "{log}");
}

#[tokio::test]
async fn later_condition_uses_a_returned_boolean_directly() {
    let f = fixture().await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"fix\"\ndependencies = [\"review\"]\nwhen = [\"review.has_issues\"]\nclaude.prompt = \"fix\"\n",
        cmd_step(
            "review",
            r#"[{ name = "review.has_issues", type = "boolean" }]"#,
            RETURN_HAS_ISSUES
        ),
    ));
    let task = f.task(Some("fix"), None).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Finished).await;

    assert_eq!(order(&f), ["fix"]);
    assert_eq!(done.passed_steps, ["review", "fix"]);
    assert!(!log.contains("skipped"), "{log}");
}

#[tokio::test]
async fn step_prompt_sees_a_property_returned_by_its_before_hook() {
    let f = fixture().await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"review_spec\"\nbefore = [\"detect_spec\"]\nclaude.prompt = \"review {{{{ spec_file }}}}\"\n",
        cmd_step(
            "detect_spec",
            r#"["spec_file"]"#,
            r#"echo '{"result":"success","summary":"Found it.","properties":{"spec_file":"docs/spec.md"}}'"#
        ),
    ));
    let task = f.task(Some("review_spec"), None).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Finished).await;

    assert_eq!(f.prompts(), ["review docs/spec.md"]);
    assert_eq!(done.properties, Some(json!({"spec_file": "docs/spec.md"})));
    assert_eq!(done.passed_steps, ["review_spec"]);
    assert_has(
        &log,
        "task 1: hook 'detect_spec' of step 'review_spec' summary\n\nFound it.\n\ntask 1: hook 'detect_spec' of step 'review_spec' finished: success\n",
    );
}

#[tokio::test]
async fn hook_failed_result_cancels_the_task_without_running_the_step() {
    let f = fixture().await;
    f.workflow(&format!(
        "{}{}[[steps]]\nname = \"s\"\nbefore = [\"detect_spec\", \"other\"]\nclaude.prompt = \"s\"\n",
        cmd_step(
            "detect_spec",
            r#"["spec_file"]"#,
            r#"echo '{"result":"failed","summary":"No spec."}'"#
        ),
        "[[steps]]\nname = \"other\"\nclaude.prompt = \"other\"\n\n",
    ));
    let task = f.task(Some("s"), None).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Cancelled).await;

    assert!(!f.started());
    assert_eq!(done.properties, None);
    assert_has(
        &log,
        concat!(
            "task 1: hook 'detect_spec' of step 's' summary\n",
            "\n",
            "No spec.\n",
            "\n",
            "task 1: hook 'detect_spec' of step 's' finished: failed result\n",
            "task 1: finished, now CANCELLED: hook 'detect_spec' of step 's' failed\n",
        ),
    );
}

#[tokio::test]
async fn task_changed_during_the_step_gets_no_properties() {
    let f = fixture().await;
    f.workflow(&cmd_step(
        "resolve",
        r#"["git_target_branch"]"#,
        r#"touch ../bin/ready; while [ ! -e ../bin/release ]; do sleep 0.05; done
echo '{"result":"success","properties":{"git_target_branch":"main"}}'
touch ../bin/done"#,
    ));
    let task = f.task(Some("resolve"), Some(json!({"a": 1}))).await;
    let server = spawn(&f);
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
    wait_until(|| f.stub_has("done")).await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let log = strip_timestamps(&stderr(&server.stop().await));
    let done = f.get(task.id).await;
    assert_eq!(done.status, TaskStatus::Draft);
    assert_eq!(done.properties, Some(json!({"a": 1})));
    assert_has(
        &log,
        "task 1: step 'resolve' finished: success\ntask 1: finished, now DRAFT: status changed during step 'resolve'\n",
    );
}

#[tokio::test]
async fn grouping_step_with_output_properties_passes_and_saves_nothing() {
    let f = fixture().await;
    f.workflow("[[steps]]\nname = \"group\"\noutput_properties = [\"prd_path\"]\n");
    let task = f.task(Some("group"), Some(json!({"a": 1}))).await;

    let (done, log) = run_to(&f, &task, TaskStatus::Finished).await;

    assert_eq!(done.properties, Some(json!({"a": 1})));
    assert_eq!(done.passed_steps, ["group"]);
    assert_has(&log, "task 1: step 'group' finished: success\n");
}

#[tokio::test]
async fn invalid_output_properties_reject_the_workflow() {
    let f = fixture().await;
    f.workflow(
        "[[steps]]\nname = \"group\"\noutput_properties = [\"a.\", \"garage.key\", { name = \"b\", type = \"array\" }]\n",
    );

    let output = spawn(&f).finish().await;

    assert_ne!(output.status.code(), Some(0));
    let log = stderr(&output);
    assert_has(
        &log,
        "step #1 'group': output property #1: invalid property key 'a.': each '.'-separated part must be non-empty",
    );
    assert_has(
        &log,
        "step #1 'group': output property #2: name 'garage.key' starts with 'garage', which is reserved for Garage",
    );
    assert_has(
        &log,
        "step #1 'group': output property #3: invalid type 'array': expected one of string, boolean, number",
    );
}

#[tokio::test]
async fn cancel_event_during_a_step_with_output_properties_saves_nothing() {
    let f = fixture().await;
    f.workflow(&format!(
        "{}{}",
        claude_step("resolve", r#"["git_target_branch"]"#),
        cmd_step(
            "detect",
            r#"["spec_file"]"#,
            r#"echo '{"result":"success","properties":{"spec_file":"s"}}'; touch ../bin/cmd_ready; exec sleep 30"#
        ),
    ));
    claude_returns(
        &f,
        "resolve",
        Some(
            json!({"result": "success", "summary": "s", "properties": {"git_target_branch": "main"}}),
        ),
    );
    f.write("bin/hold_resolve", "");
    let claude = f.task(Some("resolve"), None).await;
    let cmd = f.task(Some("detect"), None).await;
    let server = spawn(&f);
    wait_until(|| f.stub_has("started_resolve") && f.stub_has("cmd_ready")).await;

    server.signal(libc::SIGINT);
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    for task in [claude, cmd] {
        let kept = f.get(task.id).await;
        assert_eq!(kept.status, TaskStatus::Active);
        assert_eq!(kept.properties, None);
        assert_eq!(kept.passed_steps, Vec::<String>::new());
    }
    let log = strip_timestamps(&stderr(&output));
    assert_has(&log, "step 'resolve' finished: interrupted\n");
    assert_has(&log, "step 'detect' finished: interrupted\n");
}

#[tokio::test]
async fn graceful_stop_lets_the_step_finish_and_saves_its_properties() {
    let f = fixture().await;
    f.workflow(&cmd_step(
        "resolve",
        r#"["git_target_branch"]"#,
        r#"touch ../bin/ready; while [ ! -e ../bin/release ]; do sleep 0.05; done
echo '{"result":"success","properties":{"git_target_branch":"main"}}'"#,
    ));
    let task = f.task(Some("resolve"), None).await;
    let mut server = spawn(&f);
    wait_until(|| f.stub_has("ready")).await;

    server.type_keys(ESC);
    server.type_keys(ESC);
    f.write("bin/release", "");
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let done = f.get(task.id).await;
    assert_eq!(done.status, TaskStatus::Finished);
    assert_eq!(done.properties, Some(json!({"git_target_branch": "main"})));
}

fn timestamp_of(log: &str, needle: &str) -> DateTime<chrono::FixedOffset> {
    let line = log
        .lines()
        .find(|line| support::strip_ansi(line).ends_with(needle))
        .unwrap_or_else(|| panic!("missing {needle:?} in:\n{log}"));
    let plain = support::strip_ansi(line);
    let (stamp, _) = plain.split_once(' ').unwrap();
    DateTime::parse_from_rfc3339(stamp).unwrap()
}

#[tokio::test]
async fn claude_messages_of_concurrent_tasks_are_logged_as_they_arrive_without_tool_calls() {
    let f = fixture().await;
    f.workflow("[[steps]]\nname = \"one\"\nclaude.prompt = \"one\"\n\n[[steps]]\nname = \"two\"\nclaude.prompt = \"two\"\n");
    for name in ["one", "two"] {
        f.write(
            &format!("bin/events_{name}"),
            &stream(&[assistant(
                &format!("Working on {name}."),
                "Read",
                &json!({"file_path": format!("{name}.md")}),
            )]),
        );
    }
    for name in ["one", "two"] {
        f.write(&format!("bin/hold_{name}"), "");
        f.write(
            &format!("bin/final_{name}"),
            &format!("{}\n", result_event(None)),
        );
    }
    let one = f.task(Some("one"), None).await;
    let two = f.task(Some("two"), None).await;
    let server = spawn(&f);
    wait_until(|| f.stub_has("started_one") && f.stub_has("started_two")).await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    f.write("bin/release_one", "");
    f.write("bin/release_two", "");

    f.wait_for(one.id, TaskStatus::Finished, "one").await;
    f.wait_for(two.id, TaskStatus::Finished, "two").await;

    let output = server.stop().await;
    assert_eq!(stdout(&output), "");
    let log = stderr(&output);
    let plain = strip_timestamps(&log);
    assert!(!plain.contains("claude tool:"), "{plain}");
    assert!(!plain.contains(".md"), "{plain}");
    for (task, name) in [(one.id, "one"), (two.id, "two")] {
        let header = format!("task {task}: step '{name}'");
        let block = format!("{header}\n\nWorking on {name}.\n\n");
        assert_eq!(plain.matches(&block).count(), 1, "{plain}");
        let progress = timestamp_of(&log, &header);
        let finished = timestamp_of(
            &log,
            &format!("task {task}: step '{name}' finished: success"),
        );
        assert!(
            finished - progress >= TimeDelta::milliseconds(800),
            "{name}: progress {progress} is not logged before the step ends at {finished}"
        );
    }
}

#[tokio::test]
async fn repository_workflow_stores_prd_path_from_the_output_object() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../garage_workflow.toml");
    let source = fs::read_to_string(&path).unwrap();
    assert!(!source.contains("set-property"), "{source}");
    assert!(
        source.starts_with(
            "[properties]\nclaude.model = \"claude-opus-5-5\"\nclaude.effort = \"high\"\n"
        ),
        "{source}"
    );

    let f = fixture().await;
    f.workflow(&source);
    f.write(
        "bin/events",
        &stream(&[result_event(Some(json!({
            "result": "success",
            "summary": "Wrote the PRD.",
            "properties": {"prd_path": "/work/prd/1_feature.md"},
        })))]),
    );
    let task = f
        .task(
            Some("prd"),
            Some(json!({"proposal_path": "proposals/1.md"})),
        )
        .await;

    let (done, _) = run_to(&f, &task, TaskStatus::Finished).await;

    assert_eq!(
        done.properties,
        Some(json!({"proposal_path": "proposals/1.md", "prd_path": "/work/prd/1_feature.md"}))
    );
    let runs = f.runs();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert!(
        runs[0].starts_with("-p --model claude-opus-5-5 --effort high "),
        "{runs:?}"
    );
    assert_eq!(
        schema_arg(&runs[0])["properties"]["properties"]["required"],
        json!(["prd_path"])
    );
}
