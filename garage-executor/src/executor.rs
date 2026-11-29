use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{self, Stdio};

use garage_common::{Effort, Model, WorktreeName};
use rustix::process::{Pid, Signal, kill_process};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

const PROGRAM: &str = "claude";
const PERMISSION_MODE: &str = "auto";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub prompt: String,
    pub model: Model,
    pub effort: Effort,
    pub dir: PathBuf,
    pub worktree: Option<WorktreeName>,
}

impl Request {
    pub fn new(prompt: String, dir: PathBuf) -> Self {
        Self {
            prompt,
            model: Model::default(),
            effort: Effort::default(),
            dir,
            worktree: None,
        }
    }

    fn claude_args(&self) -> Vec<&str> {
        use garage_common::NamedEnum;
        let mut args = vec![
            "-p",
            "--model",
            self.model.as_str(),
            "--effort",
            self.effort.as_str(),
            "--permission-mode",
            PERMISSION_MODE,
        ];
        if let Some(worktree) = &self.worktree {
            args.extend(["-w", worktree.as_str()]);
        }
        args
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitStatus {
    Code(i32),
    Signal(i32),
    Unknown,
}

impl From<process::ExitStatus> for ExitStatus {
    fn from(status: process::ExitStatus) -> Self {
        match status.signal() {
            Some(signal) => Self::Signal(signal),
            None => match status.code() {
                Some(code) => Self::Code(code),
                None => Self::Unknown,
            },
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
    pub fn number(self) -> i32 {
        self.to_signal().as_raw()
    }

    fn to_signal(self) -> Signal {
        match self {
            Self::Interrupt => Signal::INT,
            Self::Terminate => Signal::TERM,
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
        Self {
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
        check_dir(&self.request.dir)?;
        command.current_dir(&self.request.dir);
        while self.signals.try_recv().is_ok() {}
        let mut child = command
            .args(self.request.claude_args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| ExecutorError::Spawn {
                program: self.program.to_string_lossy().into_owned(),
                source,
            })?;
        let stdin = child.stdin.take();
        let prompt = self.request.prompt.clone();
        tokio::spawn(async move {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(prompt.as_bytes()).await;
            }
        });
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
    let Some(raw_pid) = child.id() else { return };
    let Ok(raw_pid) = i32::try_from(raw_pid) else {
        return;
    };
    let Some(pid) = Pid::from_raw(raw_pid) else {
        return;
    };
    let _ = kill_process(pid, signal.to_signal());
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
        work: TempDir,
    }

    impl Stub {
        fn new(script: &str) -> Self {
            let dir = TempDir::new().unwrap();
            let program = dir.path().join(PROGRAM);
            fs::write(&program, format!("#!/bin/sh\ndir=${{0%/*}}\n{script}\n")).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            let work = TempDir::new().unwrap();
            Self { dir, work }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn request(&self, prompt: &str) -> Request {
            Request::new(prompt.to_owned(), self.work.path().to_owned())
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

    #[expect(
        unsafe_code,
        reason = "sigaction requires unsafe to query signal disposition"
    )]
    fn disposition(signal: libc::c_int) -> libc::sighandler_t {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::sigaction(signal, std::ptr::null(), &raw mut action) },
            0
        );
        action.sa_sigaction
    }

    #[test]
    fn new_request_uses_defaults() {
        let dir = TempDir::new().unwrap();
        let request = Request::new("hi".to_owned(), dir.path().to_owned());
        assert_eq!(request.model.as_str(), "claude-opus-5-5");
        assert_eq!(request.effort, Effort::Xhigh);
        assert_eq!(request.dir, dir.path());
        assert_eq!(request.worktree, None);
    }

    #[tokio::test]
    async fn runs_claude_in_requested_dir() {
        let stub = Stub::new(r#"pwd -P > "$dir/cwd""#);
        let work = TempDir::new().unwrap();

        stub.run(Request {
            dir: work.path().to_owned(),
            ..stub.request("hi")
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
                dir: dir.clone(),
                ..stub.request("hi")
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
    async fn passes_model_effort_and_auto_permission_mode_to_claude() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);

        let defaults = stub.run(stub.request("hi")).await.unwrap();
        let explicit = stub
            .run(Request {
                model: "claude-sonnet-5-5".parse().unwrap(),
                effort: Effort::Low,
                ..stub.request("hi")
            })
            .await
            .unwrap();

        assert_eq!(
            defaults.stdout,
            b"-p\n--model\nclaude-opus-5-5\n--effort\nxhigh\n--permission-mode\nauto\n"
        );
        assert_eq!(
            explicit.stdout,
            b"-p\n--model\nclaude-sonnet-5-5\n--effort\nlow\n--permission-mode\nauto\n"
        );
    }

    #[tokio::test]
    async fn passes_any_model_to_claude_unchanged() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);

        for model in ["claude-opus-6-0", "opus", "CLAUDE-OPUS-4-6", " my model "] {
            let output = stub
                .run(Request {
                    model: model.parse().unwrap(),
                    ..stub.request("hi")
                })
                .await
                .unwrap();

            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!("-p\n--model\n{model}\n--effort\nxhigh\n--permission-mode\nauto\n")
            );
        }
    }

    #[tokio::test]
    async fn passes_prompt_on_stdin() {
        let stub = Stub::new("cat");

        let output = stub.run(stub.request("hello world")).await.unwrap();

        assert_eq!(output.stdout, b"hello world");
    }

    #[tokio::test]
    async fn passes_prompt_starting_with_dash_on_stdin() {
        let stub = Stub::new("cat");

        let output = stub.run(stub.request("--help")).await.unwrap();

        assert_eq!(output.stdout, b"--help");
    }

    #[tokio::test]
    async fn passes_worktree_to_claude() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);

        let output = stub
            .run(Request {
                worktree: Some("feat-x".parse().unwrap()),
                ..stub.request("hi")
            })
            .await
            .unwrap();

        assert_eq!(
            output.stdout,
            b"-p\n--model\nclaude-opus-5-5\n--effort\nxhigh\n--permission-mode\nauto\n-w\nfeat-x\n"
        );
    }

    #[tokio::test]
    async fn non_zero_exit_is_a_result() {
        let stub = Stub::new("printf out; printf err >&2; exit 3");

        let output = stub.run(stub.request("hi")).await.unwrap();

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

        let output = stub.run(stub.request("hi")).await.unwrap();

        assert_eq!(output.status, ExitStatus::Signal(libc::SIGKILL));
        assert_eq!(output.stdout, b"partial");
    }

    #[tokio::test]
    async fn cancel_sends_signal_to_running_claude() {
        for signal in [CancelSignal::Interrupt, CancelSignal::Terminate] {
            let stub = Stub::new(r#"printf partial; touch "$dir/ready"; exec sleep 30"#);
            let executor = stub.executor(stub.request("hi"));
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
        let executor = stub.executor(stub.request("hi"));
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

        let err = stub.run(stub.request("")).await.unwrap_err();

        assert!(matches!(err, ExecutorError::EmptyPrompt), "{err:?}");
        assert!(!stub.path("started").exists());
    }

    #[tokio::test]
    async fn missing_claude_is_a_spawn_error() {
        let dir = TempDir::new().unwrap();
        let work = TempDir::new().unwrap();
        let executor = Executor::with_program(
            dir.path().join(PROGRAM),
            Request::new("hi".to_owned(), work.path().to_owned()),
        );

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

        let output = stub.run(stub.request("hi")).await.unwrap();

        assert_eq!(output.status, ExitStatus::Code(0));
        assert!(output.stdout == vec![b'o'; MIB], "{}", output.stdout.len());
        assert!(output.stderr == vec![b'e'; MIB], "{}", output.stderr.len());
    }

    #[tokio::test]
    async fn leaves_host_signal_handling_unchanged() {
        let before = [disposition(libc::SIGINT), disposition(libc::SIGTERM)];
        let stub = Stub::new(r#"touch "$dir/ready"; exec sleep 30"#);
        let executor = stub.executor(stub.request("hi"));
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
