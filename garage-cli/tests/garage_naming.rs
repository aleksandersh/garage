use std::fs;
use std::path::{Path, PathBuf};

const LEGACY_DATABASE: &str = concat!("autopilot", ".db");
const LEGACY_HELPER: &str = concat!("A", "ps");

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs_files(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}

fn workspace_rust_sources() -> Vec<PathBuf> {
    let root = workspace_root();
    let mut files = Vec::new();
    for entry in fs::read_dir(&root).unwrap() {
        let crate_dir = entry.unwrap().path();
        if !crate_dir.join("Cargo.toml").is_file() {
            continue;
        }
        for sub in ["src", "tests"] {
            let dir = crate_dir.join(sub);
            if dir.is_dir() {
                collect_rs_files(&dir, &mut files);
            }
        }
    }
    files
}

fn identifiers(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| !c.is_alphanumeric() && c != '_')
}

#[test]
fn sources_do_not_reference_legacy_database() {
    let sources = workspace_rust_sources();
    assert!(
        sources
            .iter()
            .any(|file| file.ends_with("garage-cli/tests/support/mod.rs"))
    );
    let offenders: Vec<_> = sources
        .iter()
        .filter(|file| fs::read_to_string(file).unwrap().contains(LEGACY_DATABASE))
        .collect();
    assert!(offenders.is_empty(), "{offenders:?}");
}

#[test]
fn sources_do_not_use_legacy_server_helper_name() {
    let offenders: Vec<_> = workspace_rust_sources()
        .into_iter()
        .filter(|file| {
            fs::read_to_string(file)
                .unwrap()
                .lines()
                .any(|line| identifiers(line).any(|word| word == LEGACY_HELPER))
        })
        .collect();
    assert!(offenders.is_empty(), "{offenders:?}");
}

#[test]
fn test_support_defines_server_helper() {
    let support = workspace_root().join("garage-cli/tests/support/mod.rs");
    let content = fs::read_to_string(support).unwrap();
    assert!(content.contains("pub struct Server {"));
    assert!(content.contains("impl Server {"));
    assert!(content.contains("impl Drop for Server {"));
}

#[test]
fn spec_documents_default_database_url() {
    let spec = fs::read_to_string(workspace_root().join("PROJECT_SPEC.md")).unwrap();
    let line = spec
        .lines()
        .find(|line| line.starts_with("- `GARAGE_DB_URL`"))
        .unwrap();
    assert!(line.contains("`sqlite://garage.db`"), "{line}");
}
