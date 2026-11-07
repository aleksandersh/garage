mod output;

use std::path::PathBuf;
use std::process::ExitCode;

use autopilot_workflow::Workflow;
use clap::Parser;

use crate::output::{WorkflowJson, print_json};

#[derive(Debug, Parser)]
#[command(
    name = "autopilot-workflow",
    about = "Parse and validate a workflow TOML file and print it as JSON"
)]
struct Cli {
    #[arg(long, help = "Path to the workflow TOML file")]
    path: PathBuf,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let message = format!("{err:#}");
            eprintln!("error: {}", message.trim_end());
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> anyhow::Result<()> {
    let workflow = Workflow::load(&cli.path)?;
    print_json(&WorkflowJson::from(&workflow))
}
