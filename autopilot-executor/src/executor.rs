use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{self, Stdio};
use std::str::FromStr;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

const PROGRAM: &str = "claude";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Effort {
    Low,
    Medium,
    High,
    #[default]
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 5] = [
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Effort {
    type Err = ParseEffortError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Effort::ALL
            .into_iter()
            .find(|effort| effort.as_str() == s)
            .ok_or_else(|| ParseEffortError(s.to_owned()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid effort '{0}': expected one of low, medium, high, xhigh, max")]
pub struct ParseEffortError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub prompt: String,
    pub model: String,
    pub effort: Effort,
    pub dir: Option<PathBuf>,
}

impl Request {
    pub const DEFAULT_MODEL: &str = "claude-opus-4-6";

    pub fn new(prompt: impl Into<String>) -> Self {
        Request {
            prompt: prompt.into(),
            model: Self::DEFAULT_MODEL.to_owned(),
            effort: Effort::default(),
            dir: None,
        }
    }

    fn claude_args(&self) -> Vec<&str> {
        let options = ["--model", &self.model, "--effort", self.effort.as_str()];
        let mut args = vec!["-p"];
        if self.prompt.starts_with('-') {
            args.extend(options);
            args.extend(["--", &self.prompt]);
        } else {
            args.push(&self.prompt);
            args.extend(options);
        }
        args
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitStatus {
    Code(i32),
    Signal(i32),
}

impl From<process::ExitStatus> for ExitStatus {
    fn from(status: process::ExitStatus) -> Self {
        match status.signal() {
            Some(signal) => ExitStatus::Signal(signal),
            None => ExitStatus::Code(status.code().unwrap_or_default()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: ExitStatus,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error("prompt must not be empty")]
    EmptyPrompt,
    #[error("cannot run claude in directory '{}'", .dir.display())]
    InvalidDir {
        dir: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to start {program}")]
    Spawn {
        program: String,
        #[source]
        source: io::Error,
    },
    #[error("I/O error while running claude")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CancelSignal {
    Interrupt,
    Terminate,
}

impl CancelSignal {
    fn number(self) -> libc::c_int {
        match self {
            CancelSignal::Interrupt => libc::SIGINT,
            CancelSignal::Terminate => libc::SIGTERM,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CancelHandle(UnboundedSender<CancelSignal>);

impl CancelHandle {
    pub fn send(&self, signal: CancelSignal) {
        let _ = self.0.send(signal);
    }

    pub fn interrupt(&self) {
        self.send(CancelSignal::Interrupt);
    }

    pub fn terminate(&self) {
        self.send(CancelSignal::Terminate);
    }
}

#[derive(Debug)]
pub struct Executor {
    program: OsString,
    request: Request,
    cancel: CancelHandle,
    signals: UnboundedReceiver<CancelSignal>,
}

impl Executor {
    pub fn new(request: Request) -> Self {
        Self::with_program(PROGRAM, request)
    }

    fn with_program(program: impl Into<OsString>, request: Request) -> Self {
        let (sender, signals) = mpsc::unbounded_channel();
        Executor {
            program: program.into(),
            request,
            cancel: CancelHandle(sender),
            signals,
        }
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    pub async fn run(mut self) -> Result<Output, ExecutorError> {
        if self.request.prompt.is_empty() {
            return Err(ExecutorError::EmptyPrompt);
        }
        let mut command = Command::new(&self.program);
        if let Some(dir) = &self.request.dir {
            check_dir(dir)?;
            command.current_dir(dir);
        }
        while self.signals.try_recv().is_ok() {}
        let mut child = command
            .args(self.request.claude_args())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| ExecutorError::Spawn {
                program: self.program.to_string_lossy().into_owned(),
                source,
            })?;
        let (stdout, stderr, status) = tokio::try_join!(
            read_to_end(child.stdout.take()),
            read_to_end(child.stderr.take()),
            wait(&mut child, &mut self.signals),
        )?;
        Ok(Output {
            stdout,
            stderr,
            status: status.into(),
        })
    }
}

fn check_dir(dir: &Path) -> Result<(), ExecutorError> {
    match fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(io::ErrorKind::NotADirectory.into()),
        Err(err) => Err(err),
    }
    .map_err(|source| ExecutorError::InvalidDir {
        dir: dir.to_owned(),
        source,
    })
}

async fn read_to_end(stream: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    if let Some(mut stream) = stream {
        stream.read_to_end(&mut buffer).await?;
    }
    Ok(buffer)
}

async fn wait(
    child: &mut Child,
    signals: &mut UnboundedReceiver<CancelSignal>,
) -> io::Result<process::ExitStatus> {
    loop {
        tokio::select! {
            status = child.wait() => return status,
            Some(signal) = signals.recv() => send_signal(child, signal),
        }
    }
}

fn send_signal(child: &Child, signal: CancelSignal) {
    if let Some(pid) = child.id() {
        unsafe {
            libc::kill(pid as libc::pid_t, signal.number());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use tempfile::TempDir;

    use super::*;

    const MIB: usize = 1 << 20;

    struct Stub {
        dir: TempDir,
    }

    impl Stub {
        fn new(script: &str) -> Self {
            let dir = TempDir::new().unwrap();
            let program = dir.path().join(PROGRAM);
            fs::write(&program, format!("#!/bin/sh\ndir=${{0%/*}}\n{script}\n")).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            Stub { dir }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn executor(&self, request: Request) -> Executor {
            Executor::with_program(self.path(PROGRAM), request)
        }

        async fn run(&self, request: Request) -> Result<Output, ExecutorError> {
            self.executor(request).run().await
        }
    }

    async fn wait_for(path: &Path) {
        for _ in 0..2000 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} did not appear", path.display());
    }

    fn disposition(signal: libc::c_int) -> libc::sighandler_t {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) },
            0
        );
        action.sa_sigaction
    }

    #[test]
    fn effort_round_trips_through_strings() {
        for effort in Effort::ALL {
            assert_eq!(effort.as_str().parse::<Effort>(), Ok(effort));
            assert_eq!(effort.to_string(), effort.as_str());
        }
    }

    #[test]
    fn unknown_effort_lists_allowed_values() {
        let err = "extreme".parse::<Effort>().unwrap_err();
        assert_eq!(err, ParseEffortError("extreme".to_owned()));
        assert!(err.to_string().contains("low, medium, high, xhigh, max"));
    }

    #[test]
    fn effort_parsing_is_case_sensitive() {
        assert!("HIGH".parse::<Effort>().is_err());
    }

    #[test]
    fn new_request_uses_defaults() {
        let request = Request::new("hi");
        assert_eq!(request.model, "claude-opus-4-6");
        assert_eq!(request.effort, Effort::Xhigh);
        assert_eq!(request.dir, None);
    }

    #[tokio::test]
    async fn runs_claude_in_requested_dir() {
        let stub = Stub::new(r#"pwd -P > "$dir/cwd""#);
        let work = TempDir::new().unwrap();

        stub.run(Request {
            dir: Some(work.path().to_owned()),
            ..Request::new("hi")
        })
        .await
        .unwrap();

        assert_eq!(
            fs::read_to_string(stub.path("cwd")).unwrap().trim_end(),
            work.path().canonicalize().unwrap().to_str().unwrap()
        );
    }

    #[tokio::test]
    async fn invalid_dir_is_rejected_without_starting_claude() {
        let stub = Stub::new(r#"touch "$dir/started""#);
        let work = TempDir::new().unwrap();
        let file = work.path().join("file");
        fs::write(&file, "").unwrap();

        for (dir, kind) in [
            (work.path().join("missing"), io::ErrorKind::NotFound),
            (file, io::ErrorKind::NotADirectory),
        ] {
            let request = Request {
                dir: Some(dir.clone()),
                ..Request::new("hi")
            };

            let err = stub.run(request).await.unwrap_err();

            match err {
                ExecutorError::InvalidDir {
                    dir: reported,
                    source,
                } => {
                    assert_eq!(reported, dir);
                    assert_eq!(source.kind(), kind);
                }
                err => panic!("unexpected error: {err:?}"),
            }
            assert!(!stub.path("started").exists());
        }
    }

    #[tokio::test]
    async fn passes_prompt_model_and_effort_to_claude() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);

        let defaults = stub.run(Request::new("hi")).await.unwrap();
        let explicit = stub
            .run(Request {
                model: "sonnet".to_owned(),
                effort: Effort::Low,
                ..Request::new("hi")
            })
            .await
            .unwrap();

        assert_eq!(
            defaults.stdout,
            b"-p\nhi\n--model\nclaude-opus-4-6\n--effort\nxhigh\n"
        );
        assert_eq!(explicit.stdout, b"-p\nhi\n--model\nsonnet\n--effort\nlow\n");
    }

    #[tokio::test]
    async fn passes_prompt_starting_with_dash_after_separator() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);

        let output = stub.run(Request::new("--help")).await.unwrap();

        assert_eq!(
            output.stdout,
            b"-p\n--model\nclaude-opus-4-6\n--effort\nxhigh\n--\n--help\n"
        );
    }

    #[tokio::test]
    async fn non_zero_exit_is_a_result() {
        let stub = Stub::new("printf out; printf err >&2; exit 3");

        let output = stub.run(Request::new("hi")).await.unwrap();

        assert_eq!(
            output,
            Output {
                stdout: b"out".to_vec(),
                stderr: b"err".to_vec(),
                status: ExitStatus::Code(3),
            }
        );
    }

    #[tokio::test]
    async fn reports_termination_by_signal() {
        let stub = Stub::new("printf partial; kill -KILL $$");

        let output = stub.run(Request::new("hi")).await.unwrap();

        assert_eq!(output.status, ExitStatus::Signal(libc::SIGKILL));
        assert_eq!(output.stdout, b"partial");
    }

    #[tokio::test]
    async fn cancel_sends_signal_to_running_claude() {
        for signal in [CancelSignal::Interrupt, CancelSignal::Terminate] {
            let stub = Stub::new(r#"printf partial; touch "$dir/ready"; exec sleep 30"#);
            let executor = stub.executor(Request::new("hi"));
            let cancel = executor.cancel_handle();

            let (output, ()) = tokio::join!(executor.run(), async {
                wait_for(&stub.path("ready")).await;
                cancel.send(signal);
            });

            let output = output.unwrap();
            assert_eq!(output.status, ExitStatus::Signal(signal.number()));
            assert_eq!(output.stdout, b"partial");
        }
    }

    #[tokio::test]
    async fn cancel_before_start_and_after_exit_does_nothing() {
        let stub = Stub::new("sleep 0.2; printf done");
        let executor = stub.executor(Request::new("hi"));
        let cancel = executor.cancel_handle();

        cancel.interrupt();
        cancel.terminate();
        let output = executor.run().await.unwrap();
        cancel.interrupt();
        cancel.terminate();

        assert_eq!(output.status, ExitStatus::Code(0));
        assert_eq!(output.stdout, b"done");
    }

    #[tokio::test]
    async fn empty_prompt_is_rejected_without_starting_claude() {
        let stub = Stub::new(r#"touch "$dir/started""#);

        let err = stub.run(Request::new("")).await.unwrap_err();

        assert!(matches!(err, ExecutorError::EmptyPrompt), "{err:?}");
        assert!(!stub.path("started").exists());
    }

    #[tokio::test]
    async fn missing_claude_is_a_spawn_error() {
        let dir = TempDir::new().unwrap();
        let executor = Executor::with_program(dir.path().join(PROGRAM), Request::new("hi"));

        let err = executor.run().await.unwrap_err();

        match err {
            ExecutorError::Spawn { program, source } => {
                assert!(program.ends_with(PROGRAM), "{program}");
                assert_eq!(source.kind(), io::ErrorKind::NotFound);
            }
            err => panic!("unexpected error: {err:?}"),
        }
    }

    #[tokio::test]
    async fn captures_large_output_on_both_streams() {
        let stub = Stub::new(
            "head -c 1048576 /dev/zero | tr '\\0' e >&2; head -c 1048576 /dev/zero | tr '\\0' o",
        );

        let output = stub.run(Request::new("hi")).await.unwrap();

        assert_eq!(output.status, ExitStatus::Code(0));
        assert!(output.stdout == vec![b'o'; MIB], "{}", output.stdout.len());
        assert!(output.stderr == vec![b'e'; MIB], "{}", output.stderr.len());
    }

    #[tokio::test]
    async fn leaves_host_signal_handling_unchanged() {
        let before = [disposition(libc::SIGINT), disposition(libc::SIGTERM)];
        let stub = Stub::new(r#"touch "$dir/ready"; exec sleep 30"#);
        let executor = stub.executor(Request::new("hi"));
        let cancel = executor.cancel_handle();

        let (output, ()) = tokio::join!(executor.run(), async {
            wait_for(&stub.path("ready")).await;
            cancel.interrupt();
        });

        assert_eq!(output.unwrap().status, ExitStatus::Signal(libc::SIGINT));
        assert_eq!(
            [disposition(libc::SIGINT), disposition(libc::SIGTERM)],
            before
        );
    }
}
