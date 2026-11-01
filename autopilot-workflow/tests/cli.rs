mod support;

use std::fs;

use support::{EXAMPLE, Workspace, fails, succeeds};

const EXAMPLE_JSON: &str = concat!(
    r#"{"steps":[{"name":"greeting","prompt":"My name is {{ user_name }}. What is yours?","#,
    r#""model":"claude-opus-4-6","effort":"xhigh","on_complete":"farewell","dependencies":[]},"#,
    r#"{"name":"farewell","prompt":"OK, bye!","model":"claude-opus-4-6","effort":"xhigh","on_complete":null,"#,
    r#""dependencies":[]}]}"#,
    "\n"
);

#[test]
fn prints_example_workflow_as_one_line_of_json() {
    let workspace = Workspace::new();
    workspace.write("example.toml", EXAMPLE);

    let stdout = succeeds(&workspace.run(&["--path", "example.toml"]));

    assert_eq!(stdout, EXAMPLE_JSON);
}

#[test]
fn accepts_path_with_equals_sign_and_absolute_path() {
    let workspace = Workspace::new();
    let absolute = workspace.write("example.toml", EXAMPLE);
    let cases: [&[&str]; 3] = [
        &["--path", "example.toml"],
        &["--path=example.toml"],
        &["--path", absolute.to_str().unwrap()],
    ];

    for args in cases {
        assert_eq!(succeeds(&workspace.run(args)), EXAMPLE_JSON, "{args:?}");
    }
}

#[test]
fn reports_each_violation_on_its_own_line() {
    let workspace = Workspace::new();
    workspace.write(
        "broken.toml",
        r#"[[steps]]
name = "greeting"
prompt = "Hi"

[[steps]]
name = "greeting"
prompt = "Hi again"

[[steps]]
name = "work"
prompt = "Do it"
effort = "extreme"

[[steps]]
name = "done"
prompt = "Bye"
on_complete = "missing"
"#,
    );

    let stderr = fails(&workspace.run(&["--path", "broken.toml"]), 1);

    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 4, "{stderr}");
    assert!(lines[0].starts_with("error:"), "{stderr}");
    assert!(lines[0].contains("broken.toml"), "{stderr}");
    assert!(lines[1].contains("duplicate name 'greeting'"), "{stderr}");
    assert!(lines[2].contains("invalid effort 'extreme'"), "{stderr}");
    assert!(lines[3].contains("on_complete 'missing'"), "{stderr}");
}

#[test]
fn prints_dependencies_and_names_undefined_ones() {
    let workspace = Workspace::new();
    workspace.write(
        "pipeline.toml",
        "[[steps]]\nname = \"prepare\"\nprompt = \"Prepare\"\n\n[[steps]]\nname = \"code\"\nprompt = \"Code\"\ndependencies = [\"prepare\"]\n",
    );
    workspace.write(
        "undefined.toml",
        "[[steps]]\nname = \"code\"\nprompt = \"Code\"\ndependencies = [\"undefined_step\"]\n",
    );

    let stdout = succeeds(&workspace.run(&["--path", "pipeline.toml"]));
    let stderr = fails(&workspace.run(&["--path", "undefined.toml"]), 1);

    assert!(
        stdout.contains(r#""name":"prepare","prompt":"Prepare","model":"claude-opus-4-6","effort":"xhigh","on_complete":null,"dependencies":[]"#),
        "{stdout}"
    );
    assert!(
        stdout.contains(r#""on_complete":null,"dependencies":["prepare"]}"#),
        "{stdout}"
    );
    assert_eq!(
        stderr.lines().nth(1),
        Some("  step #1 'code': dependency 'undefined_step' does not match any step name"),
        "{stderr}"
    );
}

#[test]
fn reports_structure_errors_with_file_and_location() {
    let workspace = Workspace::new();
    workspace.write(
        "typo.toml",
        "[[steps]]\nname = \"a\"\nprompt = \"Hi\"\non_compete = \"b\"\n",
    );

    let stderr = fails(&workspace.run(&["--path", "typo.toml"]), 1);

    assert!(stderr.starts_with("error:"), "{stderr}");
    assert!(stderr.contains("typo.toml"), "{stderr}");
    assert!(stderr.contains("line 4"), "{stderr}");
    assert!(stderr.contains("on_compete"), "{stderr}");
    assert!(!stderr.ends_with("\n\n"), "{stderr:?}");
}

#[test]
fn reports_unreadable_paths() {
    let workspace = Workspace::new();
    fs::create_dir(workspace.path().join("dir.toml")).unwrap();

    for path in ["missing.toml", "dir.toml"] {
        let stderr = fails(&workspace.run(&["--path", path]), 1);

        assert!(stderr.starts_with("error:"), "{stderr}");
        assert!(stderr.contains(path), "{stderr}");
    }
}

#[test]
fn usage_errors_exit_with_code_2() {
    let workspace = Workspace::new();
    workspace.write("example.toml", EXAMPLE);
    let cases: [(&[&str], &str); 3] = [
        (&[], "--path"),
        (&["--path", ""], "--path"),
        (&["--path", "example.toml", "--unknown"], "--unknown"),
    ];

    for (args, expected) in cases {
        let stderr = fails(&workspace.run(args), 2);

        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }
}

#[test]
fn prints_usage() {
    let workspace = Workspace::new();

    let stdout = succeeds(&workspace.run(&["--help"]));

    assert!(stdout.contains("Usage: autopilot-workflow"), "{stdout}");
    assert!(stdout.contains("--path"), "{stdout}");
}
