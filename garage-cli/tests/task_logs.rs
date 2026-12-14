mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use garage_common::{NewTask, Task, TaskStatus};
use serde_json::{Value, json};
use support::{Fixture, Server, stderr, stdout, strip_timestamps, wait_until};

const CLAUDE: &str = r#"events="$dir/events_$prompt"
[ -f "$events" ] && cat "$events"
[ -f "$dir/stderr_$prompt" ] && cat "$dir/stderr_$prompt" >&2
touch "$dir/started_$prompt"
if [ -f "$dir/hold_$prompt" ]; then
  while [ ! -e "$dir/release_$prompt" ]; do sleep 0.05; done
fi
code=0
[ -f "$dir/exit_$prompt" ] && code=$(cat "$dir/exit_$prompt")
exit "$code""#;

const CODEX: &str = r#"dir=${0%/*}
prompt=$(cat)
events="$dir/codex_events_$prompt"
[ -f "$events" ] && cat "$events"
exit 0"#;

const WORKFLOW: &str = r#"[[steps]]
name = "apply"
before = ["lint", "check"]
claude.prompt = "apply"

[[steps]]
name = "lint"
claude.prompt = "lint"

[[steps]]
name = "check"
codex.prompt = "check"

[[steps]]
name = "write"
claude.prompt = "write"

[[steps]]
name = "implement"
codex.prompt = "implement"

[[steps]]
name = "say"
cmd.cmd = "echo out; echo err >&2"
"#;

const ROTATION_SIZE: usize = 10 * 1024 * 1024;

async fn fixture() -> Fixture {
    let f = Fixture::new(CLAUDE).await;
    f.install("codex", CODEX);
    f.workflow(WORKFLOW);
    f
}

async fn named_task(f: &Fixture, name: &str, target_step: &str) -> Task {
    f.add_task(NewTask {
        project_id: f.project_id,
        name: Some(name.to_owned()),
        target_step: Some(target_step.to_owned()),
        status: Some(TaskStatus::Active),
        properties: None,
    })
    .await
}

fn spawn(f: &Fixture, log_dir: Option<&str>) -> Server {
    let mut command = f.command();
    command.arg("run").env("GARAGE_RUNNER_INTERVAL", "1");
    if let Some(dir) = log_dir {
        command.env("GARAGE_LOG_DIR", dir);
    }
    Server::start(&mut command)
}

async fn run_all(f: &Fixture, log_dir: Option<&str>, tasks: &[(&Task, TaskStatus)]) -> String {
    let mut command = f.command();
    command
        .arg("run")
        .env("GARAGE_RUNNER_INTERVAL", "1")
        .env("GARAGE_RUNNER_CONCURRENCY", "1");
    if let Some(dir) = log_dir {
        command.env("GARAGE_LOG_DIR", dir);
    }
    let server = Server::start(&mut command);
    for (task, status) in tasks {
        let target = task.target_step.clone().unwrap();
        f.wait_for(task.id, *status, &target).await;
    }
    strip_timestamps(&stderr(&server.stop().await))
}

fn stream(events: &[Value]) -> String {
    events.iter().fold(String::new(), |mut text, event| {
        text.push_str(&event.to_string());
        text.push('\n');
        text
    })
}

fn claude_says(f: &Fixture, prompt: &str, text: &str) {
    f.write(
        &format!("bin/events_{prompt}"),
        &stream(&[
            json!({"type": "system", "subtype": "init"}),
            json!({"type": "assistant", "message": {"content": [
                {"type": "text", "text": text},
                {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}},
            ]}}),
            json!({"type": "result", "subtype": "success", "result": "Done."}),
        ]),
    );
}

fn codex_says(f: &Fixture, prompt: &str, text: &str) {
    f.write(
        &format!("bin/codex_events_{prompt}"),
        &stream(&[
            json!({"type": "thread.started", "thread_id": "t1"}),
            json!({"type": "item.started", "item": {"id": "item_1", "type": "command_execution", "command": "bash -lc ls", "status": "in_progress"}}),
            json!({"type": "item.completed", "item": {"id": "item_1", "type": "command_execution", "command": "bash -lc ls", "aggregated_output": "a.rs", "exit_code": 0, "status": "completed"}}),
            json!({"type": "item.completed", "item": {"id": "item_2", "type": "agent_message", "text": text}}),
            json!({"type": "turn.completed", "usage": {}}),
        ]),
    );
}

fn assert_has(text: &str, needle: &str) {
    assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
}

fn read_log(path: &Path) -> String {
    let raw = fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    assert!(!raw.contains('\x1b'), "{raw}");
    let first = raw.lines().next().unwrap_or_default();
    assert!(
        first.starts_with("20") && first.contains("Z "),
        "no timestamp in {first:?}"
    );
    strip_timestamps(&raw)
}

fn log_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return files;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(log_files(&path));
        } else if path.extension().is_some_and(|extension| extension == "log") {
            files.push(path);
        }
    }
    files.sort();
    files
}

#[tokio::test]
async fn claude_and_codex_tool_calls_leave_the_terminal_for_steps_and_hooks() {
    let f = fixture().await;
    claude_says(&f, "apply", "Applied.");
    claude_says(&f, "lint", "Linted.");
    codex_says(&f, "check", "Checked.");
    codex_says(&f, "implement", "Implemented.");
    let apply = named_task(&f, "x", "apply").await;
    let implement = named_task(&f, "y", "implement").await;

    let log = run_all(
        &f,
        None,
        &[
            (&apply, TaskStatus::Finished),
            (&implement, TaskStatus::Finished),
        ],
    )
    .await;

    assert!(!log.contains("claude tool:"), "{log}");
    assert!(!log.contains("codex tool:"), "{log}");
    assert!(!log.contains("Bash"), "{log}");
    assert!(!log.contains("bash -lc ls"), "{log}");
    for line in [
        "task 1 'x': step 'apply' started\n",
        "task 1 'x': hook 'lint' of step 'apply' started\n",
        "task 1 'x': hook 'lint' of step 'apply' finished: success\n",
        "task 1 'x': hook 'check' of step 'apply' started\n",
        "task 1 'x': hook 'check' of step 'apply' finished: success\n",
        "task 1 'x': step 'apply' finished: success\n",
        "task 2 'y': step 'implement' started\n",
        "task 2 'y': step 'implement' finished: success\n",
    ] {
        assert_has(&log, line);
    }
}

#[tokio::test]
async fn codex_errors_and_claude_stderr_stay_in_the_terminal() {
    let f = fixture().await;
    f.write(
        "bin/codex_events_implement",
        &stream(&[
            json!({"type": "thread.started", "thread_id": "t1"}),
            json!({"type": "turn.failed", "error": {"message": "stream disconnected"}}),
        ]),
    );
    f.write("bin/stderr_write", "bad model\n");
    f.write("bin/exit_write", "1");
    let implement = named_task(&f, "x", "implement").await;
    let write = named_task(&f, "y", "write").await;

    let log = run_all(
        &f,
        None,
        &[
            (&implement, TaskStatus::Cancelled),
            (&write, TaskStatus::Cancelled),
        ],
    )
    .await;

    assert_has(
        &log,
        "task 1 'x': step 'implement' codex error: stream disconnected\n",
    );
    assert_has(&log, "task 2 'y': step 'write' claude stderr: bad model\n");
}

#[tokio::test]
async fn agent_messages_are_printed_as_blocks_naming_the_step_or_hook() {
    let f = fixture().await;
    claude_says(&f, "apply", "\n\nLine one.\n\n  Line two.\n\n");
    claude_says(&f, "lint", "Line one.\nLine two.");
    codex_says(&f, "check", "Line one.\nLine two.");
    codex_says(&f, "implement", "Line one.\nLine two.");
    let apply = named_task(&f, "x", "apply").await;
    let implement = named_task(&f, "y", "implement").await;

    let log = run_all(
        &f,
        None,
        &[
            (&apply, TaskStatus::Finished),
            (&implement, TaskStatus::Finished),
        ],
    )
    .await;

    assert_has(
        &log,
        "task 1 'x': hook 'lint' of step 'apply' started\ntask 1 'x': hook 'lint' of step 'apply'\n\nLine one.\nLine two.\n\ntask 1 'x': hook 'lint' of step 'apply' finished: success\n",
    );
    assert_has(
        &log,
        "task 1 'x': hook 'check' of step 'apply' started\ntask 1 'x': hook 'check' of step 'apply'\n\nLine one.\nLine two.\n\ntask 1 'x': hook 'check' of step 'apply' finished: success\n",
    );
    assert_has(
        &log,
        "task 1 'x': step 'apply'\n\nLine one.\n\n  Line two.\n\ntask 1 'x': step 'apply' finished: success\n",
    );
    assert_has(
        &log,
        "task 2 'y': step 'implement' started\ntask 2 'y': step 'implement'\n\nLine one.\nLine two.\n\ntask 2 'y': step 'implement' finished: success\n",
    );
    assert!(!log.contains("claude: "), "{log}");
    assert!(!log.contains("codex: "), "{log}");
}

#[tokio::test]
async fn blank_agent_messages_print_nothing() {
    let f = fixture().await;
    claude_says(&f, "write", " \n\t\n");
    codex_says(&f, "implement", "  ");
    let write = named_task(&f, "x", "write").await;
    let implement = named_task(&f, "y", "implement").await;

    let log = run_all(
        &f,
        None,
        &[
            (&write, TaskStatus::Finished),
            (&implement, TaskStatus::Finished),
        ],
    )
    .await;

    assert_has(
        &log,
        "task 1 'x': step 'write' started\ntask 1 'x': step 'write' finished: success\n",
    );
    assert_has(
        &log,
        "task 2 'y': step 'implement' started\ntask 2 'y': step 'implement' finished: success\n",
    );
}

#[tokio::test]
async fn no_log_file_is_written_without_a_log_dir_or_with_an_empty_one() {
    for log_dir in [None, Some("")] {
        let f = fixture().await;
        claude_says(&f, "write", "Written.");
        let task = named_task(&f, "x", "write").await;

        let log = run_all(&f, log_dir, &[(&task, TaskStatus::Finished)]).await;

        assert_has(&log, "task 1 'x': step 'write'\n\nWritten.\n\n");
        assert_eq!(log_files(&f.path("")), [] as [PathBuf; 0], "{log_dir:?}");
    }
}

#[tokio::test]
async fn task_log_file_holds_every_line_of_the_task_in_order() {
    let f = fixture().await;
    claude_says(&f, "write", "Line one.\nLine two.");
    let task = named_task(&f, "x", "write").await;
    let dir = f.path("garage-logs/nested");

    let terminal = run_all(
        &f,
        Some(dir.to_str().unwrap()),
        &[(&task, TaskStatus::Finished)],
    )
    .await;

    assert_eq!(log_files(&f.path("")), [dir.join("1_r00000.log")]);
    assert_eq!(
        read_log(&dir.join("1_r00000.log")),
        concat!(
            "task 1 'x': started, target step 'write'\n",
            "task 1 'x': step 'write' started\n",
            "task 1 'x': step 'write'\n",
            "\n",
            "Line one.\n",
            "Line two.\n",
            "\n",
            "task 1 'x': step 'write' claude tool: Bash {\"command\":\"ls\"}\n",
            "task 1 'x': step 'write' finished: success\n",
            "task 1 'x': finished, now FINISHED: target step 'write' passed\n",
        )
    );
    assert!(!terminal.contains("claude tool:"), "{terminal}");
}

#[tokio::test]
async fn codex_log_file_holds_messages_and_tool_calls_in_order() {
    let f = fixture().await;
    codex_says(&f, "implement", "Implemented.");
    let task = named_task(&f, "x", "implement").await;
    let dir = f.path("logs");

    run_all(
        &f,
        Some(dir.to_str().unwrap()),
        &[(&task, TaskStatus::Finished)],
    )
    .await;

    assert_has(
        &read_log(&dir.join("1_r00000.log")),
        concat!(
            "task 1 'x': step 'implement' started\n",
            "task 1 'x': step 'implement' codex tool: command_execution {\"command\":\"bash -lc ls\"}\n",
            "task 1 'x': step 'implement'\n",
            "\n",
            "Implemented.\n",
            "\n",
            "task 1 'x': step 'implement' finished: success\n",
        ),
    );
}

#[tokio::test]
async fn concurrent_tasks_write_only_their_own_lines() {
    let f = fixture().await;
    claude_says(&f, "write", "Written.");
    codex_says(&f, "implement", "Implemented.");
    f.write("bin/hold_write", "");
    let write = named_task(&f, "x", "write").await;
    let implement = named_task(&f, "y", "implement").await;
    let dir = f.path("logs");
    let server = spawn(&f, Some(dir.to_str().unwrap()));
    wait_until(|| f.stub_has("started_write")).await;
    f.wait_for(implement.id, TaskStatus::Finished, "implement")
        .await;
    f.write("bin/release_write", "");

    f.wait_for(write.id, TaskStatus::Finished, "write").await;

    server.stop().await;
    let first = read_log(&dir.join("1_r00000.log"));
    let second = read_log(&dir.join("2_r00000.log"));
    assert_has(&first, "task 1 'x': step 'write'\n\nWritten.\n\n");
    assert_has(&second, "task 2 'y': step 'implement'\n\nImplemented.\n\n");
    for (log, own, other) in [
        (&first, "task 1 'x'", "task 2"),
        (&second, "task 2 'y'", "task 1"),
    ] {
        assert!(!log.contains(other), "{log}");
        for line in log.lines().filter(|line| line.starts_with("task")) {
            assert!(line.starts_with(own), "{line}");
        }
    }
}

#[tokio::test]
async fn cmd_output_is_written_to_the_task_log_file() {
    let f = fixture().await;
    let task = named_task(&f, "x", "say").await;
    let dir = f.path("logs");
    let server = spawn(&f, Some(dir.to_str().unwrap()));

    f.wait_for(task.id, TaskStatus::Finished, "say").await;

    let output = server.stop().await;
    assert_eq!(stdout(&output), "out\n");
    assert_has(
        &strip_timestamps(&stderr(&output)),
        "task 1 'x': step 'say' cmd output\nerr\ntask 1 'x': step 'say' finished: success\n",
    );
    assert_has(
        &read_log(&dir.join("1_r00000.log")),
        "task 1 'x': step 'say' cmd output\nout\nerr\ntask 1 'x': step 'say' finished: success\n",
    );
}

#[tokio::test]
async fn workflow_reload_is_printed_to_the_terminal_only() {
    let f = fixture().await;
    claude_says(&f, "write", "Written.");
    f.write("bin/hold_write", "");
    let task = named_task(&f, "x", "write").await;
    let dir = f.path("logs");
    let server = spawn(&f, Some(dir.to_str().unwrap()));
    wait_until(|| f.stub_has("started_write")).await;

    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    f.write("bin/release_write", "");
    f.wait_for(task.id, TaskStatus::Finished, "write").await;

    let terminal = strip_timestamps(&stderr(&server.stop().await));
    assert_has(&terminal, "workflow 'garage_workflow.toml' loaded\n");
    let file = read_log(&dir.join("1_r00000.log"));
    assert_has(&file, "task 1 'x': step 'write' finished: success\n");
    assert!(!file.contains("loaded"), "{file}");
    assert!(!file.contains("server started"), "{file}");
}

#[tokio::test]
async fn relative_log_dir_is_resolved_against_the_server_directory() {
    let f = fixture().await;
    claude_says(&f, "write", "Written.");
    let task = named_task(&f, "x", "write").await;

    run_all(&f, Some("logs"), &[(&task, TaskStatus::Finished)]).await;

    assert_eq!(
        log_files(&f.path("")),
        [f.path("logs").join("1_r00000.log")]
    );
}

#[tokio::test]
async fn file_past_ten_mib_is_left_and_the_next_number_continues() {
    let f = fixture().await;
    claude_says(&f, "write", "Written.");
    let task = named_task(&f, "x", "write").await;
    let dir = f.path("logs");
    let full = "x".repeat(ROTATION_SIZE + 1);
    f.write("logs/1_r00000.log", &full);

    run_all(
        &f,
        Some(dir.to_str().unwrap()),
        &[(&task, TaskStatus::Finished)],
    )
    .await;

    assert_eq!(fs::read_to_string(dir.join("1_r00000.log")).unwrap(), full);
    assert_has(
        &read_log(&dir.join("1_r00001.log")),
        "task 1 'x': started, target step 'write'\n",
    );
    assert!(!dir.join("1_r00002.log").exists());
}

#[tokio::test]
async fn restart_appends_to_the_highest_number_and_never_deletes_a_file() {
    let f = fixture().await;
    claude_says(&f, "write", "Written.");
    let task = named_task(&f, "x", "write").await;
    let dir = f.path("logs");
    let old: Vec<String> = (0..5)
        .map(|number| format!("2026-12-14T00:00:0{number}.000000Z old {number}\n"))
        .collect();
    for (number, contents) in old.iter().enumerate() {
        f.write(&format!("logs/1_r0000{number}.log"), contents);
    }

    run_all(
        &f,
        Some(dir.to_str().unwrap()),
        &[(&task, TaskStatus::Finished)],
    )
    .await;
    let restarted = spawn(&f, Some(dir.to_str().unwrap()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    restarted.stop().await;

    for (number, contents) in old.iter().enumerate().take(4) {
        let path = dir.join(format!("1_r0000{number}.log"));
        assert_eq!(&fs::read_to_string(path).unwrap(), contents);
    }
    let last = fs::read_to_string(dir.join("1_r00004.log")).unwrap();
    assert!(last.starts_with(&old[4]), "{last}");
    assert_has(
        &strip_timestamps(&last),
        "old 4\ntask 1 'x': started, target step 'write'\n",
    );
    assert_eq!(log_files(&dir).len(), 5);
}

#[tokio::test]
async fn log_dir_that_cannot_be_created_does_not_affect_the_task() {
    let f = fixture().await;
    claude_says(&f, "write", "Written.");
    let task = named_task(&f, "x", "write").await;
    let locked = f.path("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let dir = locked.join("logs");

    let log = run_all(
        &f,
        Some(dir.to_str().unwrap()),
        &[(&task, TaskStatus::Finished)],
    )
    .await;

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!dir.exists());
    assert_eq!(f.get(task.id).await.passed_steps, ["write"]);
    assert_has(
        &log,
        &format!(
            "task 1: failed to write the log file in '{}': ",
            dir.display()
        ),
    );
    assert_has(
        &log,
        concat!(
            "task 1 'x': step 'write'\n",
            "\n",
            "Written.\n",
            "\n",
            "task 1 'x': step 'write' finished: success\n",
            "task 1 'x': finished, now FINISHED: target step 'write' passed\n",
        ),
    );
}
