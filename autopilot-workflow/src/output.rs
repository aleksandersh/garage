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
            steps: workflow.steps().iter().map(StepJson::from).collect(),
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
            name: step.name(),
            prompt: step.prompt(),
            model: step.model().as_str(),
            effort: step.effort().as_str(),
            on_complete: step.on_complete(),
            dependencies: step.dependencies(),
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
        let source = r#"
[[steps]]
name = "greeting"
prompt = "My name is {{ user_name }}. What is yours?"
model = "claude-opus-4-6"
effort = "xhigh"
on_complete = "farewell"

[[steps]]
name = "farewell"
prompt = "OK, bye!"
model = "claude-haiku-5-5"
effort = "low"
dependencies = ["greeting"]
"#;
        let workflow = Workflow::from_toml_str(source).unwrap();

        assert_eq!(workflow.steps()[0].model(), Model::ClaudeOpus4_6);
        assert_eq!(workflow.steps()[1].model(), Model::ClaudeHaiku5_5);
        assert_eq!(workflow.steps()[1].effort(), Effort::Low);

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
