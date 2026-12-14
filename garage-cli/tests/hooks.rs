mod support;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;

use garage_common::{NewTask, Task, TaskStatus, TaskUpdate};
use serde_json::{Value, json};
use support::{
    ESC, Fixture, Server, assert_postponed, sqlite_url, stderr, strip_timestamps, wait_until,
};

const ORDER: &str = r#"printf '%s\n' "$prompt" >> "$dir/order""#;
const HOLD: &str = r#"touch "$dir/started_${prompt}"; while [ ! -e "$dir/release_${prompt}" ]; do sleep 0.05; done"#;

const REVIEW: &str = r#"[[steps]]
name = "review_spec"
before = ["prepare_environment", "checkout_branch", "detect_spec"]
when = ["spec.exists == 'true'"]
after = ["log_changes", "verify_review"]
[steps.claude]
prompt = "review_spec {{ spec_file }} {{ spec.exists }}"

[[steps]]
name = "prepare_environment"
cmd.cmd = "echo prepare_environment >> ../bin/order"

[[steps]]
name = "checkout_branch"
cmd.cmd = "echo checkout_branch >> ../bin/order"

[[steps]]
name = "detect_spec"
[steps.cmd]
cmd = """
echo detect_spec >> ../bin/order
if [ -f '{{ spec_file }}' ]; then found=true; else found=false; fi
garage tasks set-property --id {{ garage.task_id }} --key spec.exists "$found" > /dev/null
"""

[[steps]]
name = "log_changes"
cmd.cmd = "echo log_changes >> ../bin/order"

[[steps]]
name = "verify_review"
claude.prompt = "verify_review"
"#;

async fn fixture(script: &str) -> Fixture {
    let f = Fixture::new(&format!("{ORDER}\n{script}")).await;
    symlink(env!("CARGO_BIN_EXE_garage"), f.path("bin/garage")).unwrap();
    f
}

fn spawn(f: &Fixture) -> Server {
    spawn_with_concurrency(f, 5)
}

fn spawn_with_concurrency(f: &Fixture, concurrency: usize) -> Server {
    Server::start(
        f.command()
            .arg("run")
            .env("GARAGE_DB_URL", sqlite_url(&f.path("garage.db")))
            .env("GARAGE_RUNNER_INTERVAL", "1")
            .env("GARAGE_RUNNER_CONCURRENCY", concurrency.to_string()),
    )
}

fn mark(name: &str) -> String {
    format!("[[steps]]\nname = \"{name}\"\ncmd.cmd = \"echo {name} >> ../bin/order\"\n\n")
}

fn order(f: &Fixture) -> Vec<String> {
    fs::read_to_string(f.path("bin/order"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn count(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

fn assert_has(text: &str, needle: &str) {
    assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
}

async fn reactivate(f: &Fixture, id: i64) {
    f.storage
        .update_task(TaskUpdate {
            id,
            status: Some(TaskStatus::Active),
            ..TaskUpdate::default()
        })
        .await
        .unwrap();
}

async fn task_in(f: &Fixture, project_id: i64, target: &str, properties: Option<Value>) -> Task {
    f.add_task(NewTask {
        project_id,
        target_step: Some(target.to_owned()),
        status: Some(TaskStatus::Active),
        properties,
        ..NewTask::default()
    })
    .await
}

#[tokio::test]
async fn review_runs_before_hooks_the_step_and_after_hooks_in_order() {
    let f = fixture("").await;
    f.workflow(REVIEW);
    f.write("work/spec.md", "");
    let task = f
        .task(Some("review_spec"), Some(json!({"spec_file": "spec.md"})))
        .await;
    let server = spawn(&f);

    let finished = f
        .wait_for(task.id, TaskStatus::Finished, "review_spec")
        .await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(
        order(&f),
        [
            "prepare_environment",
            "checkout_branch",
            "detect_spec",
            "review_spec spec.md true",
            "log_changes",
            "verify_review",
        ]
    );
    assert_eq!(finished.passed_steps, ["review_spec"]);
    assert_eq!(
        finished.properties,
        Some(json!({"spec_file": "spec.md", "spec": {"exists": "true"}}))
    );
    assert_eq!(
        count(&stderr, "task 1: started, target step"),
        1,
        "{stderr}"
    );
    assert_has(
        &stderr,
        "task 1: step 'review_spec' finished: success\ntask 1: hook 'log_changes' of step 'review_spec' started\n",
    );
    assert_has(
        &stderr,
        "task 1: hook 'verify_review' of step 'review_spec' finished: success\ntask 1: finished, now FINISHED: target step 'review_spec' passed\n",
    );
}

#[tokio::test]
async fn review_without_spec_skips_the_step_and_its_after_hooks() {
    let f = fixture("").await;
    f.workflow(REVIEW);
    let task = f
        .task(Some("review_spec"), Some(json!({"spec_file": "spec.md"})))
        .await;
    let server = spawn(&f);

    let finished = f
        .wait_for(task.id, TaskStatus::Finished, "review_spec")
        .await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(
        order(&f),
        ["prepare_environment", "checkout_branch", "detect_spec"]
    );
    assert_eq!(finished.passed_steps, ["review_spec"]);
    assert_has(
        &stderr,
        "task 1: step 'review_spec' skipped: condition 'spec.exists == 'true'' is false\ntask 1: finished, now FINISHED: target step 'review_spec' passed\n",
    );
    assert!(!stderr.contains("log_changes"), "{stderr}");
    assert!(!stderr.contains("verify_review"), "{stderr}");
}

#[tokio::test]
async fn dependencies_run_before_the_before_hooks() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}{}[[steps]]\nname = \"code\"\ndependencies = [\"prd\"]\nbefore = [\"prepare\"]\ncmd.cmd = \"echo code >> ../bin/order\"\n",
        mark("prd"),
        mark("prepare"),
    ));
    let task = f.task(Some("code"), None).await;
    let server = spawn(&f);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "code").await;

    server.stop().await;
    assert_eq!(order(&f), ["prd", "prepare", "code"]);
    assert_eq!(finished.passed_steps, ["prd", "code"]);
}

#[tokio::test]
async fn before_hook_runs_again_after_an_interruption_and_restart() {
    let f = fixture(
        r#"if [ ! -e "$dir/interrupted" ]; then trap 'exit 130' INT; touch "$dir/interrupted" "$dir/ready"; exec sleep 30; fi"#,
    )
    .await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"s\"\nbefore = [\"detect_spec\"]\nclaude.prompt = \"s\"\n",
        mark("detect_spec"),
    ));
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);
    wait_until(|| f.stub_has("ready")).await;
    server.signal(libc::SIGINT);
    let output = server.finish().await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let kept = f.get(task.id).await;
    assert_eq!(kept.status, TaskStatus::Active);
    assert!(kept.passed_steps.is_empty(), "{:?}", kept.passed_steps);

    let server = spawn(&f);
    let finished = f.wait_for(task.id, TaskStatus::Finished, "s").await;

    server.stop().await;
    assert_eq!(order(&f), ["detect_spec", "s", "detect_spec", "s"]);
    assert_eq!(finished.passed_steps, ["s"]);
}

#[tokio::test]
async fn hook_runs_its_own_before_hooks_but_not_its_dependencies() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}{}[[steps]]\nname = \"h\"\ndependencies = [\"x\"]\nbefore = [\"hh\"]\ncmd.cmd = \"echo h >> ../bin/order\"\n\n[[steps]]\nname = \"s\"\nbefore = [\"h\"]\nclaude.prompt = \"s\"\n",
        mark("x"),
        mark("hh"),
    ));
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "s").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(order(&f), ["hh", "h", "s"]);
    assert_eq!(finished.passed_steps, ["s"]);
    assert_has(
        &stderr,
        "task 1: hook 'hh' of step 'h' started\ntask 1: hook 'hh' of step 'h' finished: success\ntask 1: hook 'h' of step 's' started\n",
    );
}

#[tokio::test]
async fn hook_used_as_a_dependency_too_runs_twice_and_passes_once() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"s\"\ndependencies = [\"h\"]\nbefore = [\"h\"]\nclaude.prompt = \"s\"\n",
        mark("h"),
    ));
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "s").await;

    server.stop().await;
    assert_eq!(order(&f), ["h", "h", "s"]);
    assert_eq!(finished.passed_steps, ["h", "s"]);
}

#[tokio::test]
async fn worktree_condition_decides_whether_the_command_runs() {
    let f = fixture("").await;
    let path = f.write(
        "bin/git",
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"${0%/*}/git_runs\"\n",
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    f.workflow(
        "[[steps]]\nname = \"create_worktree\"\nwhen = [\"worktree_name is defined\"]\ncmd.cmd = \"git worktree add '.claude/worktrees/{{ worktree_name }}'\"\n\n[[steps]]\nname = \"code\"\ndependencies = [\"create_worktree\"]\ncmd.cmd = \"echo code >> ../bin/order\"\n",
    );
    let without = f.task(Some("code"), None).await;
    let server = spawn(&f);
    let finished = f.wait_for(without.id, TaskStatus::Finished, "code").await;
    assert!(!f.stub_has("git_runs"));
    let with = f
        .task(Some("code"), Some(json!({"worktree_name": "feature"})))
        .await;
    let finished_with = f.wait_for(with.id, TaskStatus::Finished, "code").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(finished.passed_steps, ["create_worktree", "code"]);
    assert_eq!(finished_with.passed_steps, ["create_worktree", "code"]);
    assert_eq!(
        fs::read_to_string(f.path("bin/git_runs")).unwrap(),
        "worktree add .claude/worktrees/feature\n"
    );
    assert_eq!(
        count(&stderr, "task 1: started, target step"),
        1,
        "{stderr}"
    );
    assert_has(
        &stderr,
        "task 1: started, target step 'code'\ntask 1: step 'create_worktree' started\ntask 1: step 'create_worktree' skipped: condition 'worktree_name is defined' is false\ntask 1: step 'code' started\n",
    );
}

#[tokio::test]
async fn step_condition_errors_draft_the_task() {
    let f = fixture("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"a\"\nwhen = [\"spec.exists\"]\ncmd.cmd = \"echo a >> ../bin/order\"\n\n",
        "[[steps]]\nname = \"b\"\nwhen = [\"missing == 'x'\"]\nclaude.prompt = \"b\"\n",
    ));
    let a = f
        .task(Some("a"), Some(json!({"spec": {"exists": "true"}})))
        .await;
    let b = f.task(Some("b"), None).await;
    let server = spawn(&f);

    let drafted_a = f.wait_for(a.id, TaskStatus::Draft, "a").await;
    let drafted_b = f.wait_for(b.id, TaskStatus::Draft, "b").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert!(order(&f).is_empty(), "{:?}", order(&f));
    assert_eq!(drafted_a.passed_steps, Vec::<String>::new());
    assert_eq!(drafted_b.passed_steps, Vec::<String>::new());
    assert_has(
        &stderr,
        "task 1: step 'a' condition 'spec.exists' failed: expected a boolean, got string 'true'\n",
    );
    assert_has(&stderr, "task 1: finished, now DRAFT: step 'a' failed\n");
    assert_has(
        &stderr,
        "task 2: step 'b' condition 'missing == 'x'' failed: ",
    );
    assert_has(&stderr, "task 2: finished, now DRAFT: step 'b' failed\n");
}

#[tokio::test]
async fn hook_condition_error_cancels_the_task() {
    let f = fixture("").await;
    f.workflow(&format!(
        "[[steps]]\nname = \"h\"\nwhen = [\"missing == 'x'\"]\ncmd.cmd = \"echo h >> ../bin/order\"\n\n{}",
        "[[steps]]\nname = \"s\"\nbefore = [\"h\"]\ncmd.cmd = \"echo s >> ../bin/order\"\n",
    ));
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);

    let cancelled = f.wait_for(task.id, TaskStatus::Cancelled, "s").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert!(order(&f).is_empty(), "{:?}", order(&f));
    assert_eq!(cancelled.passed_steps, Vec::<String>::new());
    assert_has(
        &stderr,
        "task 1: step 's' started\ntask 1: hook 'h' of step 's' condition 'missing == 'x'' failed: ",
    );
    assert_has(
        &stderr,
        "task 1: finished, now CANCELLED: hook 'h' of step 's' failed\n",
    );
}

#[tokio::test]
async fn hook_with_a_false_condition_is_skipped_with_its_after_hooks() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}{}[[steps]]\nname = \"h\"\nwhen = [\"run_h is defined\"]\nafter = [\"ha\"]\ncmd.cmd = \"echo h >> ../bin/order\"\n\n[[steps]]\nname = \"s\"\nbefore = [\"h\", \"g\"]\ncmd.cmd = \"echo s >> ../bin/order\"\n",
        mark("ha"),
        mark("g"),
    ));
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "s").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(order(&f), ["g", "s"]);
    assert_eq!(finished.passed_steps, ["s"]);
    assert_has(
        &stderr,
        "task 1: step 's' started\ntask 1: hook 'h' of step 's' skipped: condition 'run_h is defined' is false\ntask 1: hook 'g' of step 's' started\n",
    );
}

#[tokio::test]
async fn skipped_step_needs_no_project_directory_and_no_queue() {
    let f = fixture("").await;
    f.workflow(
        "[[steps]]\nname = \"a\"\nwhen = [\"enabled is defined\"]\nqueues = [\"q\"]\ncmd.cmd = \"echo a >> ../bin/order\"\n",
    );
    let missing = f.add_project("/nonexistent/garage-hooks").await;
    let task = task_in(&f, missing, "a", None).await;
    let server = spawn(&f);

    let finished = f.wait_for(task.id, TaskStatus::Finished, "a").await;

    server.stop().await;
    assert_eq!(order(&f), Vec::<String>::new());
    assert_eq!(finished.passed_steps, ["a"]);
    assert_eq!(finished.next_process_at, task.next_process_at);
}

#[tokio::test]
async fn failed_claude_target_cancels_the_task_keeping_passed_steps() {
    let f = fixture("exit 1").await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"s\"\ndependencies = [\"prep\"]\nclaude.prompt = \"s\"\n",
        mark("prep"),
    ));
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);

    let cancelled = f.wait_for(task.id, TaskStatus::Cancelled, "s").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(cancelled.passed_steps, ["prep"]);
    assert_has(
        &stderr,
        "task 1: step 's' finished: exit code 1\ntask 1: finished, now CANCELLED: step 's' failed\n",
    );
}

#[tokio::test]
async fn hook_failures_cancel_the_task_without_running_the_step() {
    let f = fixture("").await;
    f.workflow(concat!(
        "[[steps]]\nname = \"exits\"\ncmd.cmd = \"exit 1\"\n\n",
        "[[steps]]\nname = \"renders\"\ncmd.cmd = \"echo {{ missing }}\"\n\n",
        "[[steps]]\nname = \"asks\"\nclaude.prompt = \"asks\"\n\n",
        "[[steps]]\nname = \"s1\"\nbefore = [\"exits\"]\ncmd.cmd = \"echo s1 >> ../bin/order\"\n\n",
        "[[steps]]\nname = \"s2\"\nbefore = [\"renders\"]\ncmd.cmd = \"echo s2 >> ../bin/order\"\n\n",
        "[[steps]]\nname = \"s3\"\nbefore = [\"asks\"]\ncmd.cmd = \"echo s3 >> ../bin/order\"\n",
    ));
    let exits = f.task(Some("s1"), None).await;
    let renders = f.task(Some("s2"), None).await;
    let asks = f
        .task(
            Some("s3"),
            Some(json!({"asks": {"claude": {"model": " "}}})),
        )
        .await;
    let server = spawn(&f);

    for (task, target) in [(&exits, "s1"), (&renders, "s2"), (&asks, "s3")] {
        let cancelled = f.wait_for(task.id, TaskStatus::Cancelled, target).await;
        assert!(cancelled.passed_steps.is_empty(), "{cancelled:?}");
    }

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert!(order(&f).is_empty(), "{:?}", order(&f));
    assert!(!f.started());
    assert_has(
        &stderr,
        "task 1: hook 'exits' of step 's1' finished: exit code 1\ntask 1: finished, now CANCELLED: hook 'exits' of step 's1' failed\n",
    );
    assert_has(
        &stderr,
        "task 2: hook 'renders' of step 's2' finished: failed to render cmd: ",
    );
    assert_has(
        &stderr,
        "task 2: finished, now CANCELLED: hook 'renders' of step 's2' failed\n",
    );
    assert_has(
        &stderr,
        "task 3: hook 'asks' of step 's3' finished: invalid 'asks.claude.model': ",
    );
    assert_has(
        &stderr,
        "task 3: finished, now CANCELLED: hook 'asks' of step 's3' failed\n",
    );
}

#[tokio::test]
async fn failed_claude_after_hook_cancels_the_task_without_passing_the_step() {
    let f = fixture(r#"[ "$prompt" != check ]"#).await;
    f.workflow(
        "[[steps]]\nname = \"s\"\nafter = [\"check\"]\ncmd.cmd = \"echo s >> ../bin/order\"\n\n[[steps]]\nname = \"check\"\nclaude.prompt = \"check\"\n",
    );
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);

    let cancelled = f.wait_for(task.id, TaskStatus::Cancelled, "s").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(order(&f), ["s", "check"]);
    assert!(cancelled.passed_steps.is_empty(), "{cancelled:?}");
    assert_has(
        &stderr,
        "task 1: hook 'check' of step 's' finished: exit code 1\ntask 1: finished, now CANCELLED: hook 'check' of step 's' failed\n",
    );
}

#[tokio::test]
async fn task_cancelled_by_an_after_hook_reruns_every_hook_when_reactivated() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"a\"\ncmd.cmd = \"echo a >> ../bin/order; [ -e ../bin/failed ] || {{ touch ../bin/failed; exit 1; }}\"\n\n[[steps]]\nname = \"s\"\nbefore = [\"b\"]\nafter = [\"a\"]\ncmd.cmd = \"echo s >> ../bin/order\"\n",
        mark("b"),
    ));
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);
    let cancelled = f.wait_for(task.id, TaskStatus::Cancelled, "s").await;
    assert_eq!(cancelled.passed_steps, Vec::<String>::new());

    reactivate(&f, task.id).await;
    let finished = f.wait_for(task.id, TaskStatus::Finished, "s").await;

    server.stop().await;
    assert_eq!(order(&f), ["b", "s", "a", "b", "s", "a"]);
    assert_eq!(finished.passed_steps, ["s"]);
}

#[tokio::test]
async fn busy_after_hook_queue_postpones_and_reruns_the_whole_step_run() {
    let f = fixture(HOLD).await;
    f.workflow(&format!(
        "[[steps]]\nname = \"hold\"\nqueues = [\"q\"]\nclaude.prompt = \"hold\"\n\n{}[[steps]]\nname = \"check\"\nqueues = [\"q\"]\ncmd.cmd = \"echo check >> ../bin/order\"\n\n[[steps]]\nname = \"work\"\nbefore = [\"b\"]\nafter = [\"check\"]\ncmd.cmd = \"echo work >> ../bin/order\"\n",
        mark("b"),
    ));
    let holder = f.task(Some("hold"), None).await;
    let task = f.task(Some("work"), None).await;
    let server = spawn(&f);

    let postponed = f.wait_postponed(task.id, task.next_process_at).await;
    assert_postponed(&postponed, &task);
    f.write("bin/release_hold", "");
    f.wait_for(holder.id, TaskStatus::Finished, "hold").await;
    f.make_ready(task.id).await;
    let finished = f.wait_for(task.id, TaskStatus::Finished, "work").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    let worked: Vec<String> = order(&f)
        .into_iter()
        .filter(|line| line != "hold")
        .collect();
    assert_eq!(worked, ["b", "work", "b", "work", "check"]);
    assert_eq!(finished.passed_steps, ["work"]);
    assert_has(
        &stderr,
        "task 2: step 'work' finished: success\ntask 2: stopped, still ACTIVE: hook 'check' of step 'work' postponed\n",
    );
    assert_eq!(
        count(&stderr, "task 2: started, target step"),
        2,
        "{stderr}"
    );
}

#[tokio::test]
async fn busy_queues_postpone_silently_before_anything_started_and_with_a_line_after() {
    let f = fixture(HOLD).await;
    f.workflow(&format!(
        "[[steps]]\nname = \"hold\"\nqueues = [\"q\"]\nclaude.prompt = \"hold\"\n\n{}[[steps]]\nname = \"h\"\nqueues = [\"q\"]\ncmd.cmd = \"echo h >> ../bin/order\"\n\n[[steps]]\nname = \"first\"\nbefore = [\"h\"]\ncmd.cmd = \"echo first >> ../bin/order\"\n\n[[steps]]\nname = \"later\"\nbefore = [\"b\"]\nqueues = [\"q\"]\ncmd.cmd = \"echo later >> ../bin/order\"\n",
        mark("b"),
    ));
    let holder = f.task(Some("hold"), None).await;
    let first = f.task(Some("first"), None).await;
    let later = f.task(Some("later"), None).await;
    let server = spawn(&f);

    let postponed_first = f.wait_postponed(first.id, first.next_process_at).await;
    let postponed_later = f.wait_postponed(later.id, later.next_process_at).await;
    assert_postponed(&postponed_first, &first);
    assert_postponed(&postponed_later, &later);
    f.write("bin/release_hold", "");
    f.wait_for(holder.id, TaskStatus::Finished, "hold").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(count(&stderr, "task 2:"), 0, "{stderr}");
    assert_has(
        &stderr,
        "task 3: hook 'b' of step 'later' finished: success\ntask 3: stopped, still ACTIVE: step 'later' postponed\n",
    );
    let worked: Vec<String> = order(&f)
        .into_iter()
        .filter(|line| line != "hold")
        .collect();
    assert_eq!(worked, ["b"]);
}

#[tokio::test]
async fn hook_killed_by_an_outside_signal_postpones_the_task() {
    let f = fixture("").await;
    f.workflow(
        "[[steps]]\nname = \"h\"\ncmd.cmd = \"kill -KILL $$\"\n\n[[steps]]\nname = \"s\"\nbefore = [\"h\"]\ncmd.cmd = \"echo s >> ../bin/order\"\n",
    );
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);

    let postponed = f.wait_postponed(task.id, task.next_process_at).await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_postponed(&postponed, &task);
    assert_eq!(order(&f), Vec::<String>::new());
    assert_has(
        &stderr,
        &format!(
            "task 1: hook 'h' of step 's' finished: signal {}\ntask 1: stopped, still ACTIVE: hook 'h' of step 's' killed by a signal, postponed\n",
            libc::SIGKILL
        ),
    );
}

#[tokio::test]
async fn interrupt_stops_a_running_before_hook_and_keeps_the_task_active() {
    let f = fixture(r#"trap 'exit 130' INT; touch "$dir/ready"; exec sleep 30"#).await;
    f.workflow(
        "[[steps]]\nname = \"h\"\nclaude.prompt = \"h\"\n\n[[steps]]\nname = \"s\"\nbefore = [\"h\"]\ncmd.cmd = \"echo s >> ../bin/order\"\n",
    );
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);
    wait_until(|| f.stub_has("ready")).await;

    server.signal(libc::SIGINT);
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stderr = strip_timestamps(&stderr(&output));
    assert_has(
        &stderr,
        "task 1: hook 'h' of step 's' finished: interrupted\ntask 1: stopped, still ACTIVE: hook 'h' of step 's' interrupted\n",
    );
    let kept = f.get(task.id).await;
    assert_eq!(kept.status, TaskStatus::Active);
    assert_eq!(kept.passed_steps, Vec::<String>::new());
    assert_eq!(order(&f), ["h"]);
}

#[tokio::test]
async fn double_esc_during_a_before_hook_lets_it_finish_and_does_not_start_the_step() {
    let f = fixture("").await;
    f.workflow(
        "[[steps]]\nname = \"h\"\ncmd.cmd = \"touch ../bin/ready; while [ ! -e ../bin/release ]; do sleep 0.05; done\"\n\n[[steps]]\nname = \"s\"\nbefore = [\"h\"]\nclaude.prompt = \"s\"\n",
    );
    let task = f.task(Some("s"), None).await;
    let mut server = spawn(&f);
    wait_until(|| f.stub_has("ready")).await;

    server.type_keys(ESC);
    server.type_keys(ESC);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(server.is_running());
    f.write("bin/release", "");
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stderr = strip_timestamps(&stderr(&output));
    assert_has(
        &stderr,
        "task 1: hook 'h' of step 's' finished: success\ntask 1: stopped, still ACTIVE: step 's' interrupted\n",
    );
    assert!(!f.started());
    let kept = f.get(task.id).await;
    assert_eq!(kept.status, TaskStatus::Active);
    assert_eq!(kept.passed_steps, Vec::<String>::new());
}

#[tokio::test]
async fn double_esc_during_a_step_lets_it_and_its_after_hooks_finish() {
    let f =
        fixture(r#"touch "$dir/ready"; while [ ! -e "$dir/release" ]; do sleep 0.05; done"#).await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"s\"\nafter = [\"a\"]\nclaude.prompt = \"s\"\n",
        mark("a"),
    ));
    let task = f.task(Some("s"), None).await;
    let mut server = spawn(&f);
    wait_until(|| f.stub_has("ready")).await;

    server.type_keys(ESC);
    server.type_keys(ESC);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(server.is_running());
    f.write("bin/release", "");
    let output = server.finish().await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stderr = strip_timestamps(&stderr(&output));
    assert_has(
        &stderr,
        "task 1: step 's' finished: success\ntask 1: hook 'a' of step 's' started\ntask 1: hook 'a' of step 's' finished: success\ntask 1: finished, now FINISHED: target step 's' passed\n",
    );
    assert_eq!(order(&f), ["s", "a"]);
    let saved = f.get(task.id).await;
    assert_eq!(saved.status, TaskStatus::Finished);
    assert_eq!(saved.passed_steps, ["s"]);
}

#[tokio::test]
async fn hook_drafting_the_task_stops_the_step_run() {
    let f = fixture("").await;
    f.workflow(
        "[[steps]]\nname = \"h\"\ncmd.cmd = \"garage tasks update --id {{ garage.task_id }} --status DRAFT > /dev/null\"\n\n[[steps]]\nname = \"s\"\nbefore = [\"h\"]\ncmd.cmd = \"echo s >> ../bin/order\"\n",
    );
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);

    let drafted = f.wait_for(task.id, TaskStatus::Draft, "s").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(order(&f), Vec::<String>::new());
    assert_eq!(drafted.passed_steps, Vec::<String>::new());
    assert_has(
        &stderr,
        "task 1: finished, now DRAFT: status changed during hook 'h' of step 's'\n",
    );
}

#[tokio::test]
async fn log_shows_the_run_start_the_hook_and_then_the_step() {
    let f = fixture(r#"echo "said $prompt""#).await;
    f.workflow(&format!(
        "{}[[steps]]\nname = \"s\"\nbefore = [\"h\"]\nclaude.prompt = \"s\"\n",
        mark("h"),
    ));
    let task = f.task(Some("s"), None).await;
    let server = spawn(&f);

    f.wait_for(task.id, TaskStatus::Finished, "s").await;

    let output = server.stop().await;
    let stderr = strip_timestamps(&stderr(&output));
    assert_has(
        &stderr,
        concat!(
            "task 1: started, target step 's'\n",
            "task 1: step 's' started\n",
            "task 1: hook 'h' of step 's' started\n",
            "task 1: hook 'h' of step 's' finished: success\n",
            "task 1: step 's'\n",
            "\n",
            "said s\n",
            "\n",
            "task 1: step 's' finished: success\n",
            "task 1: finished, now FINISHED: target step 's' passed\n",
        ),
    );
    assert_eq!(support::stdout(&output), "");
}

#[tokio::test]
async fn reload_with_an_invalid_hook_keeps_the_current_workflow() {
    let f = fixture("").await;
    f.workflow(&mark("s"));
    let sentinel = f.task(Some("s"), None).await;
    let server = Server::start(
        f.command()
            .arg("run")
            .env("GARAGE_DB_URL", sqlite_url(&f.path("garage.db")))
            .env("GARAGE_RUNNER_INTERVAL", "60"),
    );
    f.wait_for(sentinel.id, TaskStatus::Finished, "s").await;

    f.workflow(
        "[[steps]]\nname = \"s\"\nbefore = [\"missing\"]\ncmd.cmd = \"echo changed >> ../bin/order\"\n",
    );
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let task = f.task(Some("s"), None).await;
    server.signal(libc::SIGUSR1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(f.get(task.id).await.status, TaskStatus::Active);

    f.workflow(&mark("s"));
    server.signal(libc::SIGUSR1);
    f.wait_for(task.id, TaskStatus::Finished, "s").await;

    let stderr = stderr(&server.stop().await);
    assert_has(
        &stderr,
        "step #1 's': before hook 'missing' does not match any step name",
    );
    assert_eq!(order(&f), ["s", "s"]);
}
