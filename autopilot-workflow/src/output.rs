use std::io::{self, Write};

use autopilot_workflow::{Step, Workflow};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct WorkflowJson<'a> {
    steps: Vec<StepJson<'a>>,
}

impl<'a> From<&'a Workflow> for WorkflowJson<'a> {
    fn from(workflow: &'a Workflow) -> Self {
        WorkflowJson {
            steps: workflow.steps.iter().map(StepJson::from).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StepJson<'a> {
    name: &'a str,
    prompt: &'a str,
    model: &'static str,
    effort: &'static str,
    on_complete: Option<&'a str>,
    dependencies: &'a [String],
}

impl<'a> From<&'a Step> for StepJson<'a> {
    fn from(step: &'a Step) -> Self {
        StepJson {
            name: &step.name,
            prompt: &step.prompt,
            model: step.model.as_str(),
            effort: step.effort.as_str(),
            on_complete: step.on_complete.as_deref(),
            dependencies: &step.dependencies,
        }
    }
}

pub fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    writeln!(stdout)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use autopilot_common::{Effort, Model};

    use super::*;

    #[test]
    fn step_keys_are_ordered_and_missing_on_complete_is_null() {
        let workflow = Workflow {
            steps: vec![
                Step {
                    name: "greeting".to_owned(),
                    prompt: "My name is {{ user_name }}. What is yours?".to_owned(),
                    model: Model::ClaudeOpus4_6,
                    effort: Effort::Xhigh,
                    on_complete: Some("farewell".to_owned()),
                    dependencies: Vec::new(),
                },
                Step {
                    name: "farewell".to_owned(),
                    prompt: "OK, bye!".to_owned(),
                    model: Model::ClaudeHaiku5_5,
                    effort: Effort::Low,
                    on_complete: None,
                    dependencies: vec!["greeting".to_owned()],
                },
            ],
        };

        assert_eq!(
            serde_json::to_string(&WorkflowJson::from(&workflow)).unwrap(),
            concat!(
                r#"{"steps":[{"name":"greeting","prompt":"My name is {{ user_name }}. What is yours?","#,
                r#""model":"claude-opus-4-6","effort":"xhigh","on_complete":"farewell","dependencies":[]},"#,
                r#"{"name":"farewell","prompt":"OK, bye!","model":"claude-haiku-5-5","effort":"low","on_complete":null,"#,
                r#""dependencies":["greeting"]}]}"#
            )
        );
    }
}
