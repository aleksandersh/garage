use std::path::Path;

use autopilot_workflow::{Step, Workflow};

fn project_workflow() -> Workflow {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow_path = manifest_dir.join("../autopilot_workflow.toml");
    Workflow::load(&workflow_path).unwrap()
}

#[test]
fn last_step_is_git_commit_changes() {
    let workflow = project_workflow();

    let last = workflow.steps().last().unwrap();

    assert_eq!(last.name(), "git:commit_changes");
}

#[test]
fn prd_step_prompt_uses_proposal_path() {
    let workflow = project_workflow();

    let prd = workflow.step("prd").unwrap();

    assert!(
        prd.prompt().contains("{{ proposal_path }}"),
        "prd step prompt should use proposal_path: {}",
        prd.prompt()
    );
    assert!(
        !prd.prompt().contains("proposal_file"),
        "prd step prompt should not use proposal_file: {}",
        prd.prompt()
    );
}

#[test]
fn step_dependency_chain() {
    let workflow = project_workflow();

    let steps: Vec<&str> = workflow.steps().iter().map(Step::name).collect();

    assert_eq!(
        steps,
        [
            "prd",
            "implement_prd",
            "verify_quality",
            "fast_development",
            "git:commit_changes"
        ]
    );
}

#[test]
fn fast_development_depends_on_verify_quality() {
    let workflow = project_workflow();

    let fast_dev = workflow.step("fast_development").unwrap();

    assert_eq!(fast_dev.dependencies(), ["verify_quality"]);
}

#[test]
fn git_commit_changes_depends_on_fast_development() {
    let workflow = project_workflow();

    let step = workflow.step("git:commit_changes").unwrap();

    assert_eq!(step.dependencies(), ["fast_development"]);
}
