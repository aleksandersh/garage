use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

const DB_VARS: [&str; 2] = ["AUTOPILOT_DB_URL", "AUTOPILOT_DB_MAX_CONNECTIONS"];

pub fn run(dir: &Path, vars: &[(&str, &str)], args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_autopilot-storage"));
    command.current_dir(dir).args(args);
    for var in DB_VARS {
        command.env_remove(var);
    }
    command.envs(vars.iter().copied());
    command.output().unwrap()
}

pub fn succeeds(output: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    assert!(stdout.ends_with('\n'), "{stdout:?}");
    assert_eq!(stdout.lines().count(), 1, "{stdout:?}");
    serde_json::from_str(&stdout).unwrap()
}

#[allow(dead_code)]
pub fn fails(output: &Output, code: i32) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(code), "{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert_ne!(stderr, "");
    stderr
}
