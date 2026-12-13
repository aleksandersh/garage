mod support;

use std::fs;
use std::os::unix::fs::symlink;

use garage_common::{NewTask, Task, TaskProperty, TaskStatus};
use serde_json::{Value, json};
use support::{Fixture, Server, assert_postponed, sqlite_url, stderr, strip_timestamps};

const DEFAULT_ARGS: &str = "-p --model claude-opus-5-5 --effort xhigh --permission-mode auto --output-format stream-json --verbose";
const CREATE_ON_W: &str =
    r#"args="$*"; case "$args" in *" -w "*) mkdir -p ".claude/worktrees/${args##* -w }";; esac"#;

async fn fixture(script: &str) -> Fixture {
    let f = Fixture::new(script).await;
    symlink(env!("CARGO_BIN_EXE_garage"), f.path("bin/garage")).unwrap();
    f
}

fn spawn(f: &Fixture, concurrency: usize) -> Server {
    Server::start(
        f.command()
            .arg("run")
            .env("GARAGE_DB_URL", sqlite_url(&f.path("garage.db")))
            .env("GARAGE_RUNNER_INTERVAL", "1")
            .env("GARAGE_RUNNER_CONCURRENCY", concurrency.to_string()),
    )
}

fn dir(f: &Fixture, name: &str) -> String {
    let path = format!("{}/{name}", f.root());
    fs::create_dir_all(&path).unwrap();
    path
}

fn claude_worktree(f: &Fixture, name: &str) -> String {
    format!("{}/.claude/worktrees/{name}", f.work_dir())
}

fn target(path: &str) -> Value {
    json!({"git": {"target_worktree": path}})
}

fn claude(name: &str, extra: &str) -> String {
    format!("[[steps]]\nname = \"{name}\"\n{extra}claude.prompt = \"{name}\"\n\n")
}

fn recording(f: &Fixture, name: &str, extra: &str) -> String {
    let log = f.path("bin/cmd_cwds");
    format!(
        "[[steps]]\nname = \"{name}\"\n{extra}cmd.cmd = \"printf '%s %s\\\\n' {name} \\\"$(pwd -P)\\\" >> '{}'\"\n\n",
        log.display()
    )
}

fn cmd_cwds(f: &Fixture) -> Vec<String> {
    fs::read_to_string(f.path("bin/cmd_cwds"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn with_w(name: &str) -> String {
    format!("{DEFAULT_ARGS} -w {name}")
}

async fn finish(f: &Fixture, task: &Task, target: &str) -> Task {
    f.wait_for(task.id, TaskStatus::Finished, target).await
}

async fn cancel(f: &Fixture, task: &Task, target: &str) -> Task {
    f.wait_for(task.id, TaskStatus::Cancelled, target).await
}

fn assert_has(stderr: &str, line: &str) {
    assert!(stderr.contains(line), "{line}\n---\n{stderr}");
}

async fn store_legacy_task(f: &Fixture, target_step: &str, properties: &Value) -> i64 {
    let pool = sqlx::SqlitePool::connect(&sqlite_url(&f.path("garage.db")))
        .await
        .unwrap();
    let id = sqlx::query_scalar(
        "INSERT INTO tasks (
            project_id, status, target_step, passed_steps, properties, created_at, updated_at,
            next_process_at
         )
         VALUES (?1, 'ACTIVE', ?2, jsonb('[]'), jsonb(?3), 1700000000, 1700000000, 1700000000)
         RETURNING id",
    )
    .bind(f.project_id)
    .bind(target_step)
    .bind(properties.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    id
}

#[tokio::test]
async fn steps_run_in_the_project_directory_without_a_target_worktree() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}{}",
        claude("code", ""),
        recording(&f, "test", "dependencies = [\"code\"]\n")
    ));
    let without = f.task(Some("test"), Some(json!({"a": 1}))).await;
    let empty = f.task(Some("test"), Some(json!({"git": {}}))).await;
    let server = spawn(&f, 1);

    finish(&f, &without, "test").await;
    let finished = finish(&f, &empty, "test").await;

    server.stop().await;
    assert_eq!(f.runs(), [DEFAULT_ARGS, DEFAULT_ARGS]);
    assert_eq!(f.cwds(), [f.work_dir(), f.work_dir()]);
    let work = f.work_dir();
    assert_eq!(
        cmd_cwds(&f),
        [format!("test {work}"), format!("test {work}")]
    );
    assert_eq!(finished.properties, Some(json!({"git": {}})));
}

#[tokio::test]
async fn claude_runs_in_the_project_directory_with_the_name_of_a_claude_worktree() {
    let f = fixture(CREATE_ON_W).await;
    f.workflow(&format!(
        "{}{}{}",
        recording(&f, "early", ""),
        claude("code", ""),
        recording(&f, "test", "dependencies = [\"code\"]\n"),
    ));
    let worktree = claude_worktree(&f, "feat-x");
    let early = f.task(Some("early"), Some(target(&worktree))).await;
    let server = spawn(&f, 1);

    let cancelled = cancel(&f, &early, "early").await;
    assert!(!fs::exists(&worktree).unwrap());
    let task = f.task(Some("test"), Some(target(&worktree))).await;
    let finished = finish(&f, &task, "test").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(cancelled.properties, early.properties);
    assert_has(
        &stderr,
        &format!(
            "task 1: step 'early' finished: git.target_worktree '{worktree}' does not exist\ntask 1: finished, now CANCELLED: step 'early' failed\n"
        ),
    );
    assert_eq!(f.runs(), [with_w("feat-x")]);
    assert_eq!(f.cwds(), [f.work_dir()]);
    assert_eq!(cmd_cwds(&f), [format!("test {worktree}")]);
    assert_eq!(finished.passed_steps, ["code", "test"]);
}

#[tokio::test]
async fn nested_and_relative_claude_worktree_names_are_passed_with_w() {
    let f = fixture("").await;
    f.workflow(&claude("code", ""));
    let nested = f
        .task(Some("code"), Some(target(&claude_worktree(&f, "feat/x"))))
        .await;
    let relative = f.task(Some("code"), None).await;
    f.storage
        .set_task_property(TaskProperty {
            task_id: relative.id,
            key: "git.target_worktree".parse().unwrap(),
            value: json!("./.claude/worktrees/feat-x/"),
        })
        .await
        .unwrap();
    let server = spawn(&f, 1);

    finish(&f, &nested, "code").await;
    let finished = finish(&f, &relative, "code").await;

    server.stop().await;
    assert_eq!(
        finished.properties,
        Some(target(&claude_worktree(&f, "feat-x")))
    );
    assert_eq!(f.runs(), [with_w("feat/x"), with_w("feat-x")]);
    assert_eq!(f.cwds(), [f.work_dir(), f.work_dir()]);
    assert!(!fs::exists(claude_worktree(&f, "feat-x")).unwrap());
}

#[tokio::test]
async fn invalid_worktree_names_and_the_worktrees_directory_are_ordinary_directories() {
    let f = fixture("").await;
    f.workflow(&claude("code", ""));
    let invalid_name = claude_worktree(&f, "-x");
    let worktrees = format!("{}/.claude/worktrees", f.work_dir());
    fs::create_dir_all(&invalid_name).unwrap();
    let in_invalid_name = f.task(Some("code"), Some(target(&invalid_name))).await;
    let in_worktrees = f.task(Some("code"), Some(target(&worktrees))).await;
    let server = spawn(&f, 1);

    finish(&f, &in_invalid_name, "code").await;
    finish(&f, &in_worktrees, "code").await;

    server.stop().await;
    assert_eq!(f.runs(), [DEFAULT_ARGS, DEFAULT_ARGS]);
    assert_eq!(f.cwds(), [invalid_name, worktrees]);
}

#[tokio::test]
async fn missing_ordinary_directories_cancel_claude_steps() {
    let f = fixture("").await;
    f.workflow(&claude("code", ""));
    let missing = [
        claude_worktree(&f, "-x"),
        format!("{}/.claude/worktrees", f.work_dir()),
        format!("{}2/.claude/worktrees/x", f.work_dir()),
    ];
    let mut tasks = Vec::new();
    for path in &missing {
        tasks.push(f.task(Some("code"), Some(target(path))).await);
    }
    let server = spawn(&f, 1);

    for task in &tasks {
        let cancelled = cancel(&f, task, "code").await;
        assert_eq!(cancelled.properties, task.properties);
        assert_eq!(cancelled.passed_steps, Vec::<String>::new());
    }

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert!(!f.started());
    for (task, path) in tasks.iter().zip(&missing) {
        let id = task.id;
        assert_has(
            &stderr,
            &format!(
                "task {id}: step 'code' finished: git.target_worktree '{path}' does not exist\ntask {id}: finished, now CANCELLED: step 'code' failed\n"
            ),
        );
    }
}

#[tokio::test]
async fn steps_and_hooks_run_in_another_directory() {
    let f = fixture("").await;
    let wt = dir(&f, "wt-1");
    f.workflow(&format!(
        "{}{}{}{}",
        claude(
            "code",
            "before = [\"prep_cmd\", \"prep_claude\"]\nafter = [\"after_cmd\"]\n"
        ),
        recording(&f, "prep_cmd", ""),
        claude("prep_claude", ""),
        recording(&f, "after_cmd", ""),
    ));
    let task = f.task(Some("code"), Some(target(&wt))).await;
    let server = spawn(&f, 1);

    finish(&f, &task, "code").await;

    server.stop().await;
    assert_eq!(f.runs(), [DEFAULT_ARGS, DEFAULT_ARGS]);
    assert_eq!(f.prompts(), ["prep_claude", "code"]);
    assert_eq!(f.cwds(), [wt.clone(), wt.clone()]);
    assert_eq!(
        cmd_cwds(&f),
        [format!("prep_cmd {wt}"), format!("after_cmd {wt}")]
    );
}

#[tokio::test]
async fn missing_directory_fails_the_step_before_its_queues_are_locked() {
    let f = fixture("").await;
    let missing = format!("{}/missing", f.root());
    f.workflow(&format!(
        "{}{}",
        claude("code", "queues = [\"q\"]\n"),
        recording(&f, "other", "queues = [\"q\"]\n"),
    ));
    let failing = f.task(Some("code"), Some(target(&missing))).await;
    let other = f.task(Some("other"), None).await;
    let server = spawn(&f, 2);

    cancel(&f, &failing, "code").await;
    let finished = finish(&f, &other, "other").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert!(!f.started());
    assert!(!fs::exists(&missing).unwrap());
    assert_eq!(finished.next_process_at, other.next_process_at);
    assert!(!stderr.contains("postponed"), "{stderr}");
    assert_has(
        &stderr,
        &format!("task 1: step 'code' finished: git.target_worktree '{missing}' does not exist\n"),
    );
    assert_has(
        &stderr,
        "task 1: finished, now CANCELLED: step 'code' failed\n",
    );
}

#[tokio::test]
async fn missing_directory_cancels_claude_and_cmd_hooks() {
    let f = fixture("").await;
    let missing = format!("{}/missing", f.root());
    f.workflow(&format!(
        "{}{}{}{}",
        "[[steps]]\nname = \"with_claude\"\nbefore = [\"claude_hook\"]\n\n",
        "[[steps]]\nname = \"with_cmd\"\nafter = [\"cmd_hook\"]\n\n",
        claude("claude_hook", ""),
        recording(&f, "cmd_hook", ""),
    ));
    let with_claude = f.task(Some("with_claude"), Some(target(&missing))).await;
    let with_cmd = f.task(Some("with_cmd"), Some(target(&missing))).await;
    let server = spawn(&f, 1);

    cancel(&f, &with_claude, "with_claude").await;
    let cancelled = cancel(&f, &with_cmd, "with_cmd").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert!(!f.started());
    assert_eq!(cmd_cwds(&f), Vec::<String>::new());
    assert_eq!(cancelled.passed_steps, Vec::<String>::new());
    assert_has(
        &stderr,
        &format!(
            "task 1: hook 'claude_hook' of step 'with_claude' finished: git.target_worktree '{missing}' does not exist\ntask 1: finished, now CANCELLED: hook 'claude_hook' of step 'with_claude' failed\n"
        ),
    );
    assert_has(
        &stderr,
        &format!(
            "task 2: hook 'cmd_hook' of step 'with_cmd' finished: git.target_worktree '{missing}' does not exist\ntask 2: finished, now CANCELLED: hook 'cmd_hook' of step 'with_cmd' failed\n"
        ),
    );
}

#[tokio::test]
async fn a_regular_file_is_not_a_directory() {
    let f = fixture("").await;
    let file = f.write("notes.txt", "x");
    let path = format!("{}/notes.txt", f.root());
    assert!(file.exists());
    f.workflow(&recording(&f, "test", ""));
    let task = f.task(Some("test"), Some(target(&path))).await;
    let server = spawn(&f, 1);

    cancel(&f, &task, "test").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(cmd_cwds(&f), Vec::<String>::new());
    assert_has(
        &stderr,
        &format!(
            "task 1: step 'test' finished: git.target_worktree '{path}' is not a directory\ntask 1: finished, now CANCELLED: step 'test' failed\n"
        ),
    );
}

#[tokio::test]
async fn missing_project_directory_postpones_before_the_target_check() {
    let f = fixture("").await;
    f.workflow(&recording(&f, "test", ""));
    let gone = f.path("gone");
    let project_id = f.add_project(gone.to_str().unwrap()).await;
    let task = f
        .add_task(NewTask {
            project_id,
            target_step: Some("test".to_owned()),
            status: Some(TaskStatus::Active),
            properties: Some(target(&format!("{}/missing", f.root()))),
            ..NewTask::default()
        })
        .await;
    let server = spawn(&f, 1);

    let postponed = f.wait_postponed(task.id, task.next_process_at).await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_postponed(&postponed, &task);
    assert!(!stderr.contains("does not exist"), "{stderr}");
}

#[tokio::test]
async fn grouping_and_skipped_steps_do_not_check_the_directory() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}{}",
        recording(&f, "skipped", "when = [\"1 == 2\"]\n"),
        "[[steps]]\nname = \"group\"\ndependencies = [\"skipped\"]\nbefore = [\"skipped\"]\n",
    ));
    let task = f
        .task(
            Some("group"),
            Some(target(&format!("{}/missing", f.root()))),
        )
        .await;
    let server = spawn(&f, 1);

    let finished = finish(&f, &task, "group").await;

    server.stop().await;
    assert_eq!(finished.passed_steps, ["skipped", "group"]);
    assert_eq!(cmd_cwds(&f), Vec::<String>::new());
}

#[tokio::test]
async fn a_returned_target_worktree_moves_the_following_steps() {
    let f = fixture("").await;
    f.workflow(&format!(
        "{}{}{}",
        "[[steps]]\nname = \"create_worktree\"\noutput_properties = [\"git.target_worktree\"]\n[steps.cmd]\ncmd = \"\"\"\nmkdir -p '../wt-{{ garage.task_id }}'\npwd -P >&2\necho '{\"result\": \"success\", \"properties\": {\"git\": {\"target_worktree\": \"../wt-{{ garage.task_id }}\"}}}'\n\"\"\"\n\n",
        claude("write_code", "dependencies = [\"create_worktree\"]\n"),
        recording(&f, "run_tests", "dependencies = [\"write_code\"]\n"),
    ));
    let task = f.task(Some("run_tests"), Some(json!({"a": 1}))).await;
    let server = spawn(&f, 1);

    let finished = finish(&f, &task, "run_tests").await;

    let stderr = stderr(&server.stop().await);
    let wt = format!("{}/wt-{}", f.root(), task.id);
    assert_eq!(
        finished.properties,
        Some(json!({"a": 1, "git": {"target_worktree": wt}}))
    );
    assert!(stderr.contains(&format!("{}\n", f.work_dir())), "{stderr}");
    assert_eq!(f.cwds(), std::slice::from_ref(&wt));
    assert_eq!(cmd_cwds(&f), [format!("run_tests {wt}")]);
}

#[tokio::test]
async fn a_before_hook_setting_the_target_worktree_moves_the_step_and_its_after_hooks() {
    let f = fixture("").await;
    let wt = dir(&f, "wt-2");
    let prepare = format!(
        "[[steps]]\nname = \"prepare\"\ncmd.cmd = \"pwd -P >> ../bin/prepare_cwd && garage tasks set-property --id {{{{ garage.task_id }}}} --key git.target_worktree '{wt}' > /dev/null\"\n\n"
    );
    f.workflow(&format!(
        "{}{prepare}{}{}",
        claude(
            "review",
            "before = [\"prepare\", \"check\"]\nafter = [\"log\"]\n"
        ),
        recording(&f, "check", ""),
        recording(&f, "log", ""),
    ));
    let task = f.task(Some("review"), None).await;
    let server = spawn(&f, 1);

    let finished = finish(&f, &task, "review").await;

    server.stop().await;
    assert_eq!(
        fs::read_to_string(f.path("bin/prepare_cwd")).unwrap(),
        format!("{}\n", f.work_dir())
    );
    assert_eq!(f.cwds(), std::slice::from_ref(&wt));
    assert_eq!(cmd_cwds(&f), [format!("check {wt}"), format!("log {wt}")]);
    assert_eq!(finished.properties, Some(target(&wt)));
}

#[tokio::test]
async fn a_blank_returned_target_worktree_cancels_the_task() {
    let f = fixture("").await;
    f.workflow(
        "[[steps]]\nname = \"resolve\"\noutput_properties = [\"git.target_worktree\"]\n[steps.cmd]\ncmd = \"\"\"echo '{\"result\": \"success\", \"properties\": {\"git\": {\"target_worktree\": \" \"}}}'\"\"\"\n",
    );
    let task = f.task(Some("resolve"), Some(json!({"a": 1}))).await;
    let server = spawn(&f, 1);

    let cancelled = cancel(&f, &task, "resolve").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(cancelled.properties, task.properties);
    assert_eq!(cancelled.passed_steps, Vec::<String>::new());
    assert_has(
        &stderr,
        "task 1: step 'resolve' finished: failed to save properties: invalid 'git.target_worktree': expected a non-blank string, got \" \"\ntask 1: finished, now CANCELLED: step 'resolve' failed\n",
    );
}

#[tokio::test]
async fn a_legacy_invalid_target_worktree_cancels_the_task() {
    let f = fixture("").await;
    f.workflow(&recording(&f, "test", ""));
    let id = store_legacy_task(&f, "test", &json!({"git": {"target_worktree": 1}})).await;
    let server = spawn(&f, 1);

    f.wait_for(id, TaskStatus::Cancelled, "test").await;

    let stderr = strip_timestamps(&stderr(&server.stop().await));
    assert_eq!(cmd_cwds(&f), Vec::<String>::new());
    assert_has(
        &stderr,
        &format!(
            "task {id}: step 'test' finished: invalid 'git.target_worktree': expected a non-blank string, got 1\ntask {id}: finished, now CANCELLED: step 'test' failed\n"
        ),
    );
}

#[tokio::test]
async fn a_default_target_worktree_applies_to_tasks_without_their_own() {
    let f = fixture("").await;
    let shared = dir(&f, "wt");
    let own = dir(&f, "own");
    f.workflow(&format!(
        "[properties]\ngit = {{ target_worktree = \"{shared}\" }}\n\n{}",
        claude("code", ""),
    ));
    let default = f.task(Some("code"), None).await;
    let empty = f.task(Some("code"), Some(json!({"git": {}}))).await;
    let with_own = f.task(Some("code"), Some(target(&own))).await;
    let server = spawn(&f, 1);

    finish(&f, &default, "code").await;
    finish(&f, &empty, "code").await;
    finish(&f, &with_own, "code").await;

    server.stop().await;
    assert_eq!(f.cwds(), [shared.clone(), shared, own]);
    assert_eq!(f.runs(), [DEFAULT_ARGS; 3]);
}

#[tokio::test]
async fn a_relative_default_is_resolved_each_time_and_never_stored() {
    let f = fixture("").await;
    let wt = dir(&f, "wt");
    f.workflow(&format!(
        "[properties]\ngit = {{ target_worktree = \"../wt\" }}\n\n{}{}",
        "[[steps]]\nname = \"code\"\nclaude.prompt = \"in {{ git.target_worktree }}\"\n\n",
        recording(&f, "test", "dependencies = [\"code\"]\n"),
    ));
    let task = f.task(Some("test"), Some(json!({"a": 1}))).await;
    let server = spawn(&f, 1);

    let finished = finish(&f, &task, "test").await;

    server.stop().await;
    assert_eq!(f.prompts(), ["in ../wt"]);
    assert_eq!(f.cwds(), std::slice::from_ref(&wt));
    assert_eq!(cmd_cwds(&f), [format!("test {wt}")]);
    assert_eq!(finished.properties, Some(json!({"a": 1})));
}

#[tokio::test]
async fn garage_creates_and_removes_no_directories() {
    let f = fixture("exit 3").await;
    let worktree = claude_worktree(&f, "feat-x");
    let wt = dir(&f, "wt");
    f.workflow(&format!(
        "{}{}",
        claude("code", ""),
        "[[steps]]\nname = \"fail\"\ncmd.cmd = \"exit 1\"\n",
    ));
    let in_claude_worktree = f.task(Some("code"), Some(target(&worktree))).await;
    let in_wt = f.task(Some("fail"), Some(target(&wt))).await;
    let server = spawn(&f, 1);

    cancel(&f, &in_claude_worktree, "code").await;
    cancel(&f, &in_wt, "fail").await;

    server.stop().await;
    assert_eq!(f.runs(), [with_w("feat-x")]);
    assert!(!fs::exists(format!("{}/.claude", f.work_dir())).unwrap());
    assert!(fs::exists(&wt).unwrap());
}
