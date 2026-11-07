use std::io::{self, Write};
use std::path::PathBuf;
use std::pin::pin;
use std::process::ExitCode;

use anyhow::Context;
use autopilot_common::{Effort, Model, WorktreeName};
use autopilot_executor::{Executor, ExitStatus, Output, Request};
use clap::Parser;
use clap::builder::{NonEmptyStringValueParser, PossibleValuesParser, TypedValueParser};
use tokio::signal::unix::{self, SignalKind};

#[derive(Debug, Parser)]
#[command(
    name = "autopilot-executor",
    about = "Run a prompt through the Claude CLI"
)]
struct Cli {
    #[arg(long, value_parser = NonEmptyStringValueParser::new(), help = "Prompt to run")]
    prompt: String,
    #[arg(long, value_parser = model_parser(), default_value_t, help = "Model to run the prompt with")]
    model: Model,
    #[arg(long, value_parser = effort_parser(), default_value_t, help = "Effort level for the run")]
    effort: Effort,
    #[arg(
        long,
        help = "Directory to run claude in, defaults to the current directory"
    )]
    dir: Option<PathBuf>,
    #[arg(long, help = "Git worktree for claude to create and work in")]
    worktree: Option<WorktreeName>,
}

impl From<Cli> for Request {
    fn from(cli: Cli) -> Self {
        Request {
            prompt: cli.prompt,
            model: cli.model,
            effort: cli.effort,
            dir: cli.dir,
            worktree: cli.worktree,
        }
    }
}

fn model_parser() -> impl TypedValueParser<Value = Model> {
    PossibleValuesParser::new(Model::ALL.map(Model::as_str)).try_map(|model| model.parse::<Model>())
}

fn effort_parser() -> impl TypedValueParser<Value = Effort> {
    PossibleValuesParser::new(Effort::ALL.map(Effort::as_str))
        .try_map(|effort| effort.parse::<Effort>())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let request: Request = cli.into();
    match run(request).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(request: Request) -> anyhow::Result<ExitCode> {
    let mut interrupts = unix::signal(SignalKind::interrupt())?;
    let mut terminations = unix::signal(SignalKind::terminate())?;
    let executor = Executor::new(request);
    let cancel = executor.cancel_handle();
    let mut execution = pin!(executor.run());
    let output = loop {
        tokio::select! {
            output = &mut execution => break output?,
            Some(()) = interrupts.recv() => cancel.interrupt(),
            Some(()) = terminations.recv() => cancel.terminate(),
        }
    };
    print_output(&output).context("failed to print claude output")?;
    Ok(exit_code(output.status))
}

fn print_output(output: &Output) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(&output.stdout)?;
    stdout.flush()?;
    let mut stderr = io::stderr().lock();
    stderr.write_all(&output.stderr)?;
    stderr.flush()
}

fn exit_code(status: ExitStatus) -> ExitCode {
    match status {
        ExitStatus::Code(code) => ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX)),
        ExitStatus::Signal(signal) => ExitCode::from(u8::try_from(128 + signal).unwrap_or(u8::MAX)),
        ExitStatus::Unknown => ExitCode::FAILURE,
    }
}
