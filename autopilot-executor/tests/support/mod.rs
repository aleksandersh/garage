use std::env;
use std::ffi::OsString;
use std::fs;
use std::iter;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use tempfile::TempDir;

const PRELUDE: &str = r#"#!/bin/sh
dir=${0%/*}
echo $$ > "$dir/pid"
printf '%s\0' "$@" > "$dir/args"
"#;
const TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

pub struct Stub {
    dir: TempDir,
}

impl Stub {
    pub fn new(script: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let program = dir.path().join("claude");
        fs::write(&program, format!("{PRELUDE}{script}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        Stub { dir }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    pub fn command(&self) -> Command {
        executor_command(self.dir.path())
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    pub fn spawn(&self, args: &[&str]) -> Child {
        self.command()
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    pub fn started(&self) -> bool {
        self.path("args").exists()
    }

    pub fn args(&self) -> Vec<String> {
        self.read("args")
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    }

    pub fn pid(&self) -> Pid {
        let raw: i32 = self.read("pid").trim().parse().unwrap();
        Pid::from_raw(raw).unwrap()
    }
}

pub fn executor_command(path_dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_autopilot-executor"));
    command.env("PATH", path_with(path_dir));
    command
}

fn path_with(dir: &Path) -> OsString {
    let original = env::var_os("PATH").unwrap_or_default();
    env::join_paths(iter::once(dir.to_path_buf()).chain(env::split_paths(&original))).unwrap()
}

pub fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "condition not met in time");
        thread::sleep(POLL_INTERVAL);
    }
}

pub fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + TIMEOUT;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("autopilot-executor did not exit in time");
        }
        thread::sleep(POLL_INTERVAL);
    }
    child.wait_with_output().unwrap()
}

pub fn send_signal(child: &Child, signal: Signal) {
    let raw_pid = i32::try_from(child.id()).unwrap();
    let pid = Pid::from_raw(raw_pid).unwrap();
    kill_process(pid, signal).unwrap();
}

pub fn is_running(pid: Pid) -> bool {
    test_kill_process(pid).is_ok()
}

pub fn succeeds(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
}

pub fn fails(output: &Output, code: i32) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(code), "{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    stderr
}
