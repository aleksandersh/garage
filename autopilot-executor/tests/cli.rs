mod support;

use std::fs;
use std::process::Stdio;

use support::{
    Stub, executor_command, fails, finish, is_running, send_signal, succeeds, wait_until,
};
use tempfile::TempDir;

const MIB: usize = 1 << 20;
const KNOWN_MODELS: &str =
    "claude-opus-4-6, claude-fable-5-1, claude-opus-5-5, claude-sonnet-5-5, claude-haiku-5-5";
const WAIT_FOR_SIGNAL: &str = r#"printf partial; touch "$dir/ready"; exec sleep 30"#;

#[test]
fn passes_default_model_effort_and_auto_permission_mode() {
    let stub = Stub::new("");

    succeeds(&stub.run(&["--prompt", "hi"]));

    assert_eq!(
        stub.args(),
        [
            "-p",
            "hi",
            "--model",
            "claude-opus-4-6",
            "--effort",
            "xhigh",
            "--permission-mode",
            "auto"
        ]
    );
}

#[test]
fn passes_given_model_and_effort_with_auto_permission_mode() {
    let stub = Stub::new("");

    succeeds(&stub.run(&[
        "--prompt",
        "hi",
        "--model",
        "claude-sonnet-5-5",
        "--effort",
        "low",
    ]));

    assert_eq!(
        stub.args(),
        [
            "-p",
            "hi",
            "--model",
            "claude-sonnet-5-5",
            "--effort",
            "low",
            "--permission-mode",
            "auto"
        ]
    );
}

#[test]
fn accepts_flags_with_equals_sign() {
    let separate = Stub::new("");
    let joined = Stub::new("");

    succeeds(&separate.run(&[
        "--prompt",
        "hi",
        "--model",
        "claude-haiku-5-5",
        "--effort",
        "max",
    ]));
    succeeds(&joined.run(&["--prompt=hi", "--model=claude-haiku-5-5", "--effort=max"]));

    assert_eq!(separate.args(), joined.args());
}

#[test]
fn passes_prompt_as_single_unchanged_argument() {
    let stub = Stub::new("");
    let prompt = "it's \"quoted\" $HOME `whoami`\nпривет";

    succeeds(&stub.run(&["--prompt", prompt]));

    assert_eq!(stub.args()[1], prompt);
}

#[test]
fn passes_prompt_starting_with_dash_as_text() {
    let stub = Stub::new("");

    succeeds(&stub.run(&["--prompt=--help"]));

    assert_eq!(
        stub.args(),
        [
            "-p",
            "--model",
            "claude-opus-4-6",
            "--effort",
            "xhigh",
            "--permission-mode",
            "auto",
            "--",
            "--help"
        ]
    );
}

#[test]
fn passes_worktree_and_runs_in_callers_directory() {
    let stub = Stub::new(r#"pwd -P > "$dir/cwd""#);
    let work = TempDir::new().unwrap();

    let output = stub
        .command()
        .args(["--worktree", "feat-x", "--prompt", "hi"])
        .current_dir(work.path())
        .output()
        .unwrap();

    succeeds(&output);
    assert_eq!(
        stub.args(),
        [
            "-p",
            "hi",
            "--model",
            "claude-opus-4-6",
            "--effort",
            "xhigh",
            "--permission-mode",
            "auto",
            "-w",
            "feat-x"
        ]
    );
    assert_eq!(
        stub.read("cwd").trim_end(),
        work.path().canonicalize().unwrap().to_str().unwrap()
    );
}

#[test]
fn usage_errors_do_not_start_claude() {
    let cases: [(&[&str], &str); 13] = [
        (&[], "--prompt"),
        (&["--prompt", ""], "--prompt"),
        (&["--prompt", "hi", "--dir", ""], "--dir"),
        (
            &["--prompt", "hi", "--worktree", ""],
            "invalid worktree name '': must not be empty",
        ),
        (
            &["--prompt", "hi", "--worktree=-x"],
            "invalid worktree name '-x': must not start with '-'",
        ),
        (
            &["--prompt", "hi", "--worktree", "a/../b"],
            "invalid worktree name 'a/../b': must not contain '.' or '..' segments",
        ),
        (
            &["--prompt", "hi", "--worktree", "feat x"],
            "contain only letters, digits, dots, underscores and dashes",
        ),
        (
            &["--prompt", "hi", "--effort", "extreme"],
            "low, medium, high, xhigh, max",
        ),
        (&["--prompt", "hi", "--effort", "HIGH"], "--effort"),
        (&["--prompt", "hi", "--model", "gpt-4"], KNOWN_MODELS),
        (&["--prompt", "hi", "--model", "opus"], "--model"),
        (&["--prompt", "hi", "--model", "CLAUDE-OPUS-4-6"], "--model"),
        (&["--prompt", "hi", "--unknown"], "--unknown"),
    ];

    for (args, expected) in cases {
        let stub = Stub::new("");

        let stderr = fails(&stub.run(args), 2);

        assert!(stderr.contains(expected), "{args:?}: {stderr}");
        assert!(!stub.started(), "{args:?}");
    }
}

#[test]
fn prints_usage() {
    let stub = Stub::new("");

    let output = stub.run(&["--help"]);

    succeeds(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "--prompt",
        "--model",
        "--effort",
        "--dir",
        "--worktree",
        KNOWN_MODELS,
        "xhigh",
    ] {
        assert!(stdout.contains(expected), "{expected}: {stdout}");
    }
    assert!(!stub.started());
}

#[test]
fn claude_reads_empty_stdin() {
    let stub = Stub::new(r#"cat > "$dir/stdin""#);
    let mut child = stub
        .command()
        .args(["--prompt", "hi"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take();

    let output = finish(child);
    drop(stdin);

    succeeds(&output);
    assert!(stub.path("stdin").exists());
    assert_eq!(stub.read("stdin"), "");
}

#[test]
fn claude_runs_in_callers_directory_and_environment() {
    let stub = Stub::new(
        r#"pwd -P > "$dir/cwd"; printf '%s' "$AUTOPILOT_EXECUTOR_TEST_VAR" > "$dir/env""#,
    );
    let work = TempDir::new().unwrap();

    let output = stub
        .command()
        .args(["--prompt", "hi"])
        .current_dir(work.path())
        .env("AUTOPILOT_EXECUTOR_TEST_VAR", "visible")
        .output()
        .unwrap();

    succeeds(&output);
    assert_eq!(
        stub.read("cwd").trim_end(),
        work.path().canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(stub.read("env"), "visible");
}

#[test]
fn claude_runs_in_given_dir() {
    let caller = TempDir::new().unwrap();
    let work = caller.path().join("work");
    fs::create_dir(&work).unwrap();
    let absolute = work.to_str().unwrap();

    for dir in [absolute, "work"] {
        let stub = Stub::new(r#"pwd -P > "$dir/cwd""#);

        let output = stub
            .command()
            .args(["--prompt", "hi", "--dir", dir])
            .current_dir(caller.path())
            .output()
            .unwrap();

        succeeds(&output);
        assert_eq!(
            stub.read("cwd").trim_end(),
            work.canonicalize().unwrap().to_str().unwrap(),
            "{dir}"
        );
    }
}

#[test]
fn reports_invalid_dir() {
    let work = TempDir::new().unwrap();
    let file = work.path().join("file");
    fs::write(&file, "").unwrap();

    for dir in [work.path().join("missing"), file] {
        let stub = Stub::new("");
        let dir = dir.to_str().unwrap();

        let stderr = fails(&stub.run(&["--prompt", "hi", "--dir", dir]), 1);

        assert!(stderr.starts_with("error:"), "{stderr}");
        assert!(stderr.contains(dir), "{stderr}");
        assert!(!stub.started(), "{dir}");
    }
}

#[test]
fn prints_claude_output_and_exits_with_its_code() {
    for code in [0, 3] {
        let stub = Stub::new(&format!("printf out; printf err >&2; exit {code}"));

        let output = stub.run(&["--prompt", "hi"]);

        assert_eq!(output.status.code(), Some(code));
        assert_eq!(output.stdout, b"out");
        assert_eq!(output.stderr, b"err");
    }
}

#[test]
fn reproduces_large_output_on_both_streams() {
    let stub = Stub::new(
        "head -c 1048576 /dev/zero | tr '\\0' e >&2; head -c 1048576 /dev/zero | tr '\\0' o",
    );

    let output = stub.run(&["--prompt", "hi"]);

    succeeds(&output);
    assert!(output.stdout == vec![b'o'; MIB], "{}", output.stdout.len());
    assert!(output.stderr == vec![b'e'; MIB], "{}", output.stderr.len());
}

#[test]
fn reports_missing_claude() {
    let empty = TempDir::new().unwrap();

    let output = executor_command(empty.path())
        .env("PATH", empty.path())
        .args(["--prompt", "hi"])
        .output()
        .unwrap();

    let stderr = fails(&output, 1);
    assert!(stderr.starts_with("error:"), "{stderr}");
    assert!(stderr.contains("claude"), "{stderr}");
}

#[test]
fn forwards_signal_and_exits_with_128_plus_signal() {
    for (signal, code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        let stub = Stub::new(WAIT_FOR_SIGNAL);
        let child = stub.spawn(&["--prompt", "hi"]);
        wait_until(|| stub.path("ready").exists());

        send_signal(&child, signal);
        let output = finish(child);

        assert_eq!(output.status.code(), Some(code), "signal {signal}");
        assert_eq!(output.stdout, b"partial");
        assert!(!is_running(stub.pid()));
    }
}

#[test]
fn mirrors_claude_result_when_it_handles_the_signal() {
    let stub = Stub::new(
        r#"trap 'printf handled; exit 0' INT; touch "$dir/ready"; while :; do sleep 0.1; done"#,
    );
    let child = stub.spawn(&["--prompt", "hi"]);
    wait_until(|| stub.path("ready").exists());

    send_signal(&child, libc::SIGINT);
    let output = finish(child);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"handled");
    assert!(!is_running(stub.pid()));
}

#[test]
fn forwards_every_repeated_signal() {
    let stub = Stub::new(concat!(
        r#"count=0; trap 'count=$((count + 1)); [ $count -ge 2 ] && exit 0' INT; "#,
        r#"touch "$dir/ready"; while :; do echo $count > "$dir/count"; sleep 0.1; done"#,
    ));
    let child = stub.spawn(&["--prompt", "hi"]);
    wait_until(|| stub.path("ready").exists());

    send_signal(&child, libc::SIGINT);
    wait_until(|| stub.read("count") == "1\n");
    send_signal(&child, libc::SIGINT);
    let output = finish(child);

    assert_eq!(output.status.code(), Some(0));
    assert!(!is_running(stub.pid()));
}
