use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn rust_sources(crate_dir: &Path) -> Vec<PathBuf> {
    let src = crate_dir.join("src");
    if !src.is_dir() {
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_rs_files(&src, &mut files);
    files
}

fn collect_rs_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}

fn source_contains(crate_dir: &Path, patterns: &[&str]) -> Vec<(PathBuf, String, String)> {
    let mut matches = Vec::new();
    for file in rust_sources(crate_dir) {
        let content = fs::read_to_string(&file).unwrap();
        for line in content.lines() {
            for &pattern in patterns {
                if line.contains(pattern) {
                    matches.push((file.clone(), pattern.to_owned(), line.trim().to_owned()));
                }
            }
        }
    }
    matches
}

const LIBRARY_CRATES: &[&str] = &[
    "garage-common",
    "garage-storage",
    "garage-workflow",
    "garage-executor",
    "garage-runner",
];

#[test]
fn library_crates_do_not_read_environment_variables() {
    let root = workspace_root();
    let patterns = &["std::env::var", "std::env::", "env::var"];
    for name in LIBRARY_CRATES {
        let matches = source_contains(&root.join(name), patterns);
        assert!(
            matches.is_empty(),
            "{name} reads environment variables: {matches:?}"
        );
    }
}

#[test]
fn cli_reads_all_four_environment_variables() {
    let root = workspace_root();
    let sources = rust_sources(&root.join("garage-cli"));
    let combined: String = sources
        .iter()
        .map(|f| fs::read_to_string(f).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    let expected: &[&[&str]] = &[
        &["GARAGE_DB_URL", "StorageConfig::URL_VAR"],
        &[
            "GARAGE_DB_MAX_CONNECTIONS",
            "StorageConfig::MAX_CONNECTIONS_VAR",
        ],
        &["GARAGE_RUNNER_INTERVAL"],
        &["GARAGE_RUNNER_CONCURRENCY"],
    ];
    for alternatives in expected {
        assert!(
            alternatives.iter().any(|alt| combined.contains(alt)),
            "garage-cli does not reference any of {alternatives:?}"
        );
    }
}

#[test]
fn runner_does_not_handle_keyboard_or_terminal() {
    let root = workspace_root();
    let patterns = &["rustix::termios", "io::stdin", "raw_mode", "RawMode"];
    let matches = source_contains(&root.join("garage-runner"), patterns);
    assert!(
        matches.is_empty(),
        "garage-runner contains terminal/keyboard code: {matches:?}"
    );
}

#[test]
fn runner_does_not_handle_unix_signals() {
    let root = workspace_root();
    let patterns = &["SignalKind", "signal::unix"];
    let matches = source_contains(&root.join("garage-runner"), patterns);
    assert!(
        matches.is_empty(),
        "garage-runner handles Unix signals directly: {matches:?}"
    );
}

#[test]
fn runner_public_api_requires_storage_config_and_event_source() {
    let root = workspace_root();
    let sources = rust_sources(&root.join("garage-runner"));
    let combined: String = sources
        .iter()
        .map(|f| fs::read_to_string(f).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined.contains("storage_config: StorageConfig"),
        "garage-runner::run() must accept StorageConfig as a parameter"
    );
    assert!(
        combined.contains("impl EventSource"),
        "garage-runner::run() must accept an EventSource parameter"
    );
}

#[test]
fn storage_cli_crate_does_not_exist() {
    let root = workspace_root();
    assert!(
        !root.join("garage-storage-cli").exists(),
        "garage-storage-cli/ directory must not exist"
    );
}

#[test]
fn no_cargo_toml_references_storage_cli() {
    let root = workspace_root();
    let workspace_toml = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(
        !workspace_toml.contains("garage-storage-cli"),
        "workspace Cargo.toml references garage-storage-cli"
    );
    for entry in fs::read_dir(&root).unwrap() {
        let entry = entry.unwrap();
        let cargo = entry.path().join("Cargo.toml");
        if cargo.exists() {
            let content = fs::read_to_string(&cargo).unwrap();
            assert!(
                !content.contains("garage-storage-cli"),
                "{} references garage-storage-cli",
                cargo.display()
            );
        }
    }
}

#[test]
fn cli_contains_keyboard_and_stop_modules() {
    let root = workspace_root();
    let cli_src = root.join("garage-cli/src");
    assert!(
        cli_src.join("keyboard.rs").exists(),
        "garage-cli must contain keyboard.rs"
    );
    assert!(
        cli_src.join("stop.rs").exists(),
        "garage-cli must contain stop.rs"
    );
}
