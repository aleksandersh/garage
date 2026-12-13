use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{self, Stdio};

use garage_common::{Effort, Model, PermissionMode, Sandbox, WorktreeName};
use rustix::process::{Pid, Signal, kill_process};
use tempfile::NamedTempFile;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

const PROGRAM: &str = "claude";
const CODEX_PROGRAM: &str = "codex";
const SHELL: &str = "/bin/sh";
const OUTPUT_FORMAT: &str = "stream-json";
const CODEX_API_KEY: &str = "CODEX_API_KEY";
const CODEX_APPROVAL_POLICY: &str = "approval_policy=\"never\"";
const CODEX_EFFORT_KEY: &str = "model_reasoning_effort";
const STDIN_PROMPT: &str = "-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Claude(ClaudeRequest),
    Codex(CodexRequest),
    Command(CommandRequest),
}

impl Request {
    pub fn dir(&self) -> &Path {
        match self {
            Self::Claude(request) => &request.dir,
            Self::Codex(request) => &request.dir,
            Self::Command(request) => &request.dir,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Claude(_) => "claude",
            Self::Codex(_) => "codex",
            Self::Command(_) => "command",
        }
    }

    fn default_program(&self) -> &'static str {
        match self {
            Self::Claude(_) => PROGRAM,
            Self::Codex(_) => CODEX_PROGRAM,
            Self::Command(_) => SHELL,
        }
    }
}

impl From<ClaudeRequest> for Request {
    fn from(request: ClaudeRequest) -> Self {
        Self::Claude(request)
    }
}

impl From<CodexRequest> for Request {
    fn from(request: CodexRequest) -> Self {
        Self::Codex(request)
    }
}

impl From<CommandRequest> for Request {
    fn from(request: CommandRequest) -> Self {
        Self::Command(request)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    pub command: String,
    pub dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeRequest {
    pub prompt: String,
    pub model: Model,
    pub effort: Effort,
    pub permission_mode: PermissionMode,
    pub dir: PathBuf,
    pub worktree: Option<WorktreeName>,
    pub json_schema: Option<String>,
}

impl ClaudeRequest {
    pub fn new(prompt: String, dir: PathBuf) -> Self {
        Self {
            prompt,
            model: Model::default(),
            effort: Effort::default(),
            permission_mode: PermissionMode::default(),
            dir,
            worktree: None,
            json_schema: None,
        }
    }

    fn claude_args(&self) -> Vec<&str> {
        let mut args = vec![
            "-p",
            "--model",
            self.model.as_str(),
            "--effort",
            self.effort.as_str(),
            "--permission-mode",
            self.permission_mode.as_str(),
            "--output-format",
            OUTPUT_FORMAT,
            "--verbose",
        ];
        if let Some(worktree) = &self.worktree {
            args.extend(["-w", worktree.as_str()]);
        }
        if let Some(schema) = &self.json_schema {
            args.extend(["--json-schema", schema.as_str()]);
        }
        args
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexRequest {
    pub prompt: String,
    pub model: Option<Model>,
    pub effort: Option<Effort>,
    pub sandbox: Sandbox,
    pub dir: PathBuf,
    pub output_schema: Option<String>,
}

impl CodexRequest {
    pub fn new(prompt: String, dir: PathBuf) -> Self {
        Self {
            prompt,
            model: None,
            effort: None,
            sandbox: Sandbox::default(),
            dir,
            output_schema: None,
        }
    }

    fn codex_args(&self, schema_file: Option<&Path>) -> Vec<OsString> {
        let mut args: Vec<OsString> = [
            "exec",
            "--json",
            "--skip-git-repo-check",
            "--sandbox",
            self.sandbox.as_str(),
            "-c",
            CODEX_APPROVAL_POLICY,
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        if let Some(model) = &self.model {
            args.extend(["--model", model.as_str()].map(OsString::from));
        }
        if let Some(effort) = &self.effort {
            args.push("-c".into());
            args.push(format!("{CODEX_EFFORT_KEY}={}", toml_string(effort.as_str())).into());
        }
        if let Some(path) = schema_file {
            args.push("--output-schema".into());
            args.push(path.as_os_str().to_owned());
        }
        args.push(STDIN_PROMPT.into());
        args
    }
}

fn toml_string(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for ch in text.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            ch if ch.is_control() => {
                let _ = write!(quoted, "\\u{:04X}", u32::from(ch));
            }
            ch => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

fn schema_file(schema: &str) -> io::Result<NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix("garage-codex-schema-")
        .suffix(".json")
        .tempfile()?;
    file.write_all(schema.as_bytes())?;
    file.flush()?;
    Ok(file)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub stream: Stream,
    pub text: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error("prompt must not be empty")]
    EmptyPrompt,
    #[error("failed to write the output schema file")]
    SchemaFile {
        #[source]
        source: io::Error,
    },
    #[error("cannot run {kind} in directory '{}'", .dir.display())]
    InvalidDir {
        kind: &'static str,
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
    #[error("I/O error while running {kind}")]
    Io {
        kind: &'static str,
        #[source]
        source: io::Error,
    },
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
    lines: Option<UnboundedSender<Line>>,
}

impl Executor {
    pub fn new(request: impl Into<Request>) -> Self {
        let request = request.into();
        Self::with_program(request.default_program(), request)
    }

    fn with_program(program: impl Into<OsString>, request: impl Into<Request>) -> Self {
        let (sender, signals) = mpsc::unbounded_channel();
        Self {
            program: program.into(),
            request: request.into(),
            cancel: CancelHandle(sender),
            signals,
            lines: None,
        }
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    pub fn lines(&mut self) -> UnboundedReceiver<Line> {
        let (sender, lines) = mpsc::unbounded_channel();
        self.lines = Some(sender);
        lines
    }

    pub async fn run(mut self) -> Result<Output, ExecutorError> {
        let kind = self.request.kind();
        let mut command = Command::new(&self.program);
        let mut _schema_file = None;
        let input = match &self.request {
            Request::Claude(request) => {
                if request.prompt.is_empty() {
                    return Err(ExecutorError::EmptyPrompt);
                }
                command.args(request.claude_args());
                Some(request.prompt.clone())
            }
            Request::Codex(request) => {
                if request.prompt.is_empty() {
                    return Err(ExecutorError::EmptyPrompt);
                }
                let file = request
                    .output_schema
                    .as_deref()
                    .map(schema_file)
                    .transpose()
                    .map_err(|source| ExecutorError::SchemaFile { source })?;
                command
                    .args(request.codex_args(file.as_ref().map(NamedTempFile::path)))
                    .env_remove(CODEX_API_KEY);
                _schema_file = file;
                Some(request.prompt.clone())
            }
            Request::Command(request) => {
                command.args(["-c", request.command.as_str()]);
                None
            }
        };
        check_dir(kind, self.request.dir())?;
        command.current_dir(self.request.dir());
        while self.signals.try_recv().is_ok() {}
        let mut child = command
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| ExecutorError::Spawn {
                program: self.program.to_string_lossy().into_owned(),
                source,
            })?;
        if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
            tokio::spawn(async move {
                let _ = stdin.write_all(input.as_bytes()).await;
            });
        }
        let lines = self.lines.take();
        let (stdout, stderr, status) = tokio::try_join!(
            read_lines(child.stdout.take(), Stream::Stdout, lines.as_ref()),
            read_lines(child.stderr.take(), Stream::Stderr, lines.as_ref()),
            wait(&mut child, &mut self.signals),
        )
        .map_err(|source| ExecutorError::Io { kind, source })?;
        Ok(Output {
            stdout,
            stderr,
            status: status.into(),
        })
    }
}

fn check_dir(kind: &'static str, dir: &Path) -> Result<(), ExecutorError> {
    match fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(io::ErrorKind::NotADirectory.into()),
        Err(err) => Err(err),
    }
    .map_err(|source| ExecutorError::InvalidDir {
        kind,
        dir: dir.to_owned(),
        source,
    })
}

async fn read_lines(
    stream: Option<impl AsyncRead + Unpin>,
    kind: Stream,
    lines: Option<&UnboundedSender<Line>>,
) -> io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let Some(stream) = stream else {
        return Ok(buffer);
    };
    let mut reader = BufReader::new(stream);
    loop {
        let start = buffer.len();
        if reader.read_until(b'\n', &mut buffer).await? == 0 {
            return Ok(buffer);
        }
        if let Some(lines) = lines {
            let line = &buffer[start..];
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            let _ = lines.send(Line {
                stream: kind,
                text: String::from_utf8_lossy(line).into_owned(),
            });
        }
    }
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
    use std::pin::pin;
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

        fn request(&self, prompt: &str) -> ClaudeRequest {
            ClaudeRequest::new(prompt.to_owned(), self.work.path().to_owned())
        }

        fn executor(&self, request: ClaudeRequest) -> Executor {
            Executor::with_program(self.path(PROGRAM), request)
        }

        async fn run(&self, request: ClaudeRequest) -> Result<Output, ExecutorError> {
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
        let request = ClaudeRequest::new("hi".to_owned(), dir.path().to_owned());
        assert_eq!(request.model.as_str(), "claude-opus-5-5");
        assert_eq!(request.effort.as_str(), "xhigh");
        assert_eq!(request.permission_mode.as_str(), "auto");
        assert_eq!(request.dir, dir.path());
        assert_eq!(request.worktree, None);
        assert_eq!(request.json_schema, None);
    }

    #[tokio::test]
    async fn runs_claude_in_requested_dir() {
        let stub = Stub::new(r#"pwd -P > "$dir/cwd""#);
        let work = TempDir::new().unwrap();

        stub.run(ClaudeRequest {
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
            let request = ClaudeRequest {
                dir: dir.clone(),
                ..stub.request("hi")
            };

            let err = stub.run(request).await.unwrap_err();

            match err {
                ExecutorError::InvalidDir {
                    kind: "claude",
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
            .run(ClaudeRequest {
                model: "claude-sonnet-5-5".parse().unwrap(),
                effort: "low".parse().unwrap(),
                ..stub.request("hi")
            })
            .await
            .unwrap();

        assert_eq!(
            defaults.stdout,
            b"-p\n--model\nclaude-opus-5-5\n--effort\nxhigh\n--permission-mode\nauto\n--output-format\nstream-json\n--verbose\n"
        );
        assert_eq!(
            explicit.stdout,
            b"-p\n--model\nclaude-sonnet-5-5\n--effort\nlow\n--permission-mode\nauto\n--output-format\nstream-json\n--verbose\n"
        );
    }

    #[tokio::test]
    async fn passes_any_model_to_claude_unchanged() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);

        for model in ["claude-opus-6-0", "opus", "CLAUDE-OPUS-4-6", " my model "] {
            let output = stub
                .run(ClaudeRequest {
                    model: model.parse().unwrap(),
                    ..stub.request("hi")
                })
                .await
                .unwrap();

            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!(
                    "-p\n--model\n{model}\n--effort\nxhigh\n--permission-mode\nauto\n--output-format\nstream-json\n--verbose\n"
                )
            );
        }
    }

    #[tokio::test]
    async fn passes_any_permission_mode_to_claude_unchanged() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);

        for mode in ["acceptEdits", "plan", "someFutureMode", "PLAN", " plan "] {
            let output = stub
                .run(ClaudeRequest {
                    permission_mode: mode.parse().unwrap(),
                    ..stub.request("hi")
                })
                .await
                .unwrap();

            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!(
                    "-p\n--model\nclaude-opus-5-5\n--effort\nxhigh\n--permission-mode\n{mode}\n--output-format\nstream-json\n--verbose\n"
                )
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
            .run(ClaudeRequest {
                worktree: Some("feat-x".parse().unwrap()),
                ..stub.request("hi")
            })
            .await
            .unwrap();

        assert_eq!(
            output.stdout,
            b"-p\n--model\nclaude-opus-5-5\n--effort\nxhigh\n--permission-mode\nauto\n--output-format\nstream-json\n--verbose\n-w\nfeat-x\n"
        );
    }

    #[tokio::test]
    async fn passes_json_schema_to_claude_after_the_other_arguments() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);
        let schema = r#"{"type":"object","required":["result","summary"]}"#;

        let output = stub
            .run(ClaudeRequest {
                worktree: Some("feat-x".parse().unwrap()),
                json_schema: Some(schema.to_owned()),
                ..stub.request("hi")
            })
            .await
            .unwrap();

        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "-p\n--model\nclaude-opus-5-5\n--effort\nxhigh\n--permission-mode\nauto\n--output-format\nstream-json\n--verbose\n-w\nfeat-x\n--json-schema\n{schema}\n"
            )
        );
    }

    #[tokio::test]
    async fn streams_output_lines_as_they_arrive() {
        let stub = Stub::new(
            r#"printf 'one\n'; printf 'err\n' >&2; until [ -f "$dir/go" ]; do sleep 0.01; done; printf 'two\n\nlast'"#,
        );
        let mut executor = stub.executor(stub.request("hi"));
        let mut lines = executor.lines();

        let (output, first) = tokio::join!(executor.run(), async {
            let first = lines.recv().await.unwrap();
            fs::write(stub.path("go"), "").unwrap();
            first
        });

        let output = output.unwrap();
        let mut rest = Vec::new();
        while let Ok(line) = lines.try_recv() {
            rest.push(line);
        }
        let line = |stream, text: &str| Line {
            stream,
            text: text.to_owned(),
        };
        assert!(
            first == line(Stream::Stdout, "one") || first == line(Stream::Stderr, "err"),
            "{first:?}"
        );
        let mut all = vec![first];
        all.extend(rest);
        let stdout: Vec<&Line> = all
            .iter()
            .filter(|line| line.stream == Stream::Stdout)
            .collect();
        let stderr: Vec<&Line> = all
            .iter()
            .filter(|line| line.stream == Stream::Stderr)
            .collect();
        assert_eq!(
            stdout,
            [
                &line(Stream::Stdout, "one"),
                &line(Stream::Stdout, "two"),
                &line(Stream::Stdout, ""),
                &line(Stream::Stdout, "last"),
            ]
        );
        assert_eq!(stderr, [&line(Stream::Stderr, "err")]);
        assert_eq!(output.stdout, b"one\ntwo\n\nlast");
        assert_eq!(output.stderr, b"err\n");
    }

    #[tokio::test]
    async fn sends_no_lines_unless_asked() {
        let stub = Stub::new("printf 'one\ntwo\n'");

        let output = stub.run(stub.request("hi")).await.unwrap();

        assert_eq!(output.stdout, b"one\ntwo\n");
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
            ClaudeRequest::new("hi".to_owned(), work.path().to_owned()),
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

    fn command(command: &str, dir: &Path) -> Executor {
        Executor::new(CommandRequest {
            command: command.to_owned(),
            dir: dir.to_owned(),
        })
    }

    #[tokio::test]
    async fn runs_command_through_the_shell_in_the_requested_dir() {
        let work = TempDir::new().unwrap();
        fs::create_dir(work.path().join("scripts")).unwrap();
        let script = work.path().join("scripts").join("greeting.sh");
        fs::write(&script, "#!/bin/sh\nprintf 'Hello from %s' \"$(pwd -P)\"\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let output = command("./scripts/greeting.sh", work.path())
            .run()
            .await
            .unwrap();

        assert_eq!(output.status, ExitStatus::Code(0));
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "Hello from {}",
                work.path().canonicalize().unwrap().display()
            )
        );
    }

    #[tokio::test]
    async fn command_supports_shell_syntax_and_variables() {
        let work = TempDir::new().unwrap();

        let output = command(
            r#"GREETING=World; echo "Hello, \"$GREETING\"!" && printf two | tr a-z A-Z"#,
            work.path(),
        )
        .run()
        .await
        .unwrap();

        assert_eq!(output.stdout, b"Hello, \"World\"!\nTWO");
    }

    #[tokio::test]
    async fn command_gets_no_input() {
        let work = TempDir::new().unwrap();

        let output = command("cat; echo end", work.path()).run().await.unwrap();

        assert_eq!(output.status, ExitStatus::Code(0));
        assert_eq!(output.stdout, b"end\n");
    }

    #[tokio::test]
    async fn command_exit_code_and_streams_are_a_result() {
        let work = TempDir::new().unwrap();

        let output = command("printf out; printf err >&2; exit 3", work.path())
            .run()
            .await
            .unwrap();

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
    async fn command_in_invalid_dir_is_rejected_without_running() {
        let work = TempDir::new().unwrap();
        let marker = work.path().join("started");
        let missing = work.path().join("missing");

        let err = command(&format!("touch '{}'", marker.display()), &missing)
            .run()
            .await
            .unwrap_err();

        assert!(
            matches!(&err, ExecutorError::InvalidDir { kind: "command", dir, .. } if *dir == missing),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            format!("cannot run command in directory '{}'", missing.display())
        );
        assert!(!marker.exists());
    }

    async fn cancel_repeatedly(executor: Executor, ready: &Path, signal: CancelSignal) -> Output {
        let cancel = executor.cancel_handle();
        let mut run = pin!(executor.run());
        loop {
            tokio::select! {
                output = &mut run => return output.unwrap(),
                () = tokio::time::sleep(Duration::from_millis(50)) => {
                    if ready.exists() {
                        cancel.send(signal);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn cancel_sends_signal_to_running_command() {
        for signal in [CancelSignal::Interrupt, CancelSignal::Terminate] {
            let work = TempDir::new().unwrap();
            let executor = command("printf partial; touch ready; exec sleep 30", work.path());

            let output = cancel_repeatedly(executor, &work.path().join("ready"), signal).await;

            assert_eq!(output.status, ExitStatus::Signal(signal.number()));
            assert_eq!(output.stdout, b"partial");
        }
    }

    #[tokio::test]
    async fn cancel_stops_a_single_sleep_command() {
        let work = TempDir::new().unwrap();
        let executor = command("sleep 30", work.path());

        let output = cancel_repeatedly(executor, work.path(), CancelSignal::Interrupt).await;

        assert_eq!(output.status, ExitStatus::Signal(libc::SIGINT));
    }

    #[tokio::test]
    async fn passes_any_effort_to_claude_unchanged() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);

        for effort in ["Max", "turbo", " high "] {
            let output = stub
                .run(ClaudeRequest {
                    effort: effort.parse().unwrap(),
                    ..stub.request("hi")
                })
                .await
                .unwrap();

            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!(
                    "-p\n--model\nclaude-opus-5-5\n--effort\n{effort}\n--permission-mode\nauto\n--output-format\nstream-json\n--verbose\n"
                )
            );
        }
    }

    impl Stub {
        fn codex(&self, prompt: &str) -> CodexRequest {
            CodexRequest::new(prompt.to_owned(), self.work.path().to_owned())
        }

        async fn run_codex(&self, request: CodexRequest) -> Result<Output, ExecutorError> {
            Executor::with_program(self.path(PROGRAM), request)
                .run()
                .await
        }
    }

    const CODEX_DEFAULT_ARGS: &str = "exec\n--json\n--skip-git-repo-check\n--sandbox\nworkspace-write\n-c\napproval_policy=\"never\"\n";

    #[test]
    fn new_codex_request_has_no_model_effort_or_schema() {
        let request = CodexRequest::new("hi".to_owned(), PathBuf::from("/work"));

        assert_eq!(request.model, None);
        assert_eq!(request.effort, None);
        assert_eq!(request.sandbox.as_str(), "workspace-write");
        assert_eq!(request.output_schema, None);
        assert_eq!(Executor::new(request).program, OsString::from("codex"));
    }

    #[tokio::test]
    async fn runs_codex_exec_without_a_model_or_effort_by_default() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);

        let output = stub.run_codex(stub.codex("hi")).await.unwrap();

        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{CODEX_DEFAULT_ARGS}-\n")
        );
    }

    #[tokio::test]
    async fn passes_model_effort_and_sandbox_to_codex_unchanged() {
        let stub = Stub::new(r#"printf '%s\n' "$@""#);

        let output = stub
            .run_codex(CodexRequest {
                model: Some(" M2 ".parse().unwrap()),
                effort: Some("minimal".parse().unwrap()),
                sandbox: "some-future-mode".parse().unwrap(),
                ..stub.codex("hi")
            })
            .await
            .unwrap();

        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "exec\n--json\n--skip-git-repo-check\n--sandbox\nsome-future-mode\n-c\napproval_policy=\"never\"\n--model\n M2 \n-c\nmodel_reasoning_effort=\"minimal\"\n-\n"
        );
    }

    #[test]
    fn codex_effort_is_quoted_as_a_toml_string() {
        for (effort, quoted) in [
            ("high", r#""high""#),
            (r#"a"b\c"#, r#""a\"b\\c""#),
            ("tab\there", r#""tab\u0009here""#),
            ("é", r#""é""#),
        ] {
            assert_eq!(toml_string(effort), quoted, "{effort:?}");
        }
    }

    #[tokio::test]
    async fn passes_the_codex_prompt_on_stdin_and_runs_in_the_requested_dir() {
        let stub = Stub::new(r#"cat > "$dir/prompt"; pwd -P > "$dir/cwd""#);

        stub.run_codex(stub.codex("-n Implement it\nwith care"))
            .await
            .unwrap();

        assert_eq!(
            fs::read_to_string(stub.path("prompt")).unwrap(),
            "-n Implement it\nwith care"
        );
        assert_eq!(
            fs::read_to_string(stub.path("cwd")).unwrap().trim_end(),
            stub.work.path().canonicalize().unwrap().to_str().unwrap()
        );
    }

    #[tokio::test]
    async fn writes_the_codex_output_schema_to_a_file_passed_before_the_prompt() {
        let stub = Stub::new(
            r#"while [ "$1" != "--output-schema" ]; do shift; done
cat "$2" > "$dir/schema"
printf '%s\n' "$2" > "$dir/schema_path"
printf '%s\n' "$3""#,
        );
        let schema = r#"{"type":"object"}"#;

        let output = stub
            .run_codex(CodexRequest {
                output_schema: Some(schema.to_owned()),
                ..stub.codex("hi")
            })
            .await
            .unwrap();

        assert_eq!(fs::read_to_string(stub.path("schema")).unwrap(), schema);
        assert_eq!(output.stdout, b"-\n");
        let path = fs::read_to_string(stub.path("schema_path")).unwrap();
        assert!(
            !Path::new(path.trim_end()).exists(),
            "schema file {path} was not removed"
        );
    }

    #[tokio::test]
    async fn codex_streams_lines_and_reports_its_exit_code() {
        let stub = Stub::new(r#"echo '{"type":"turn.started"}'; echo 'boom' >&2; exit 1"#);
        let mut executor = Executor::with_program(stub.path(PROGRAM), stub.codex("hi"));
        let mut lines = executor.lines();

        let output = executor.run().await.unwrap();

        assert_eq!(output.status, ExitStatus::Code(1));
        let mut received = Vec::new();
        while let Ok(line) = lines.try_recv() {
            received.push((line.stream, line.text));
        }
        received.sort_by_key(|(stream, _)| *stream == Stream::Stderr);
        assert_eq!(
            received,
            [
                (Stream::Stdout, r#"{"type":"turn.started"}"#.to_owned()),
                (Stream::Stderr, "boom".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn cancel_sends_signal_to_running_codex() {
        let stub = Stub::new(
            r#"trap 'exit 1' INT
touch "$dir/ready"
while :; do sleep 0.05; done"#,
        );
        let executor = Executor::with_program(stub.path(PROGRAM), stub.codex("hi"));
        let cancel = executor.cancel_handle();
        let mut run = pin!(executor.run());
        let ready = stub.path("ready");

        let output = loop {
            tokio::select! {
                output = &mut run => break output.unwrap(),
                () = tokio::time::sleep(Duration::from_millis(20)) => {
                    if ready.exists() {
                        cancel.interrupt();
                    }
                }
            }
        };

        assert_eq!(output.status, ExitStatus::Code(1));
    }

    #[tokio::test]
    async fn missing_codex_is_a_spawn_error() {
        let work = TempDir::new().unwrap();
        let request = CodexRequest::new("hi".to_owned(), work.path().to_owned());

        let err = Executor::with_program(work.path().join("codex"), request)
            .run()
            .await
            .unwrap_err();

        assert!(matches!(err, ExecutorError::Spawn { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn empty_codex_prompt_is_rejected_without_starting_codex() {
        let stub = Stub::new(r#"touch "$dir/started""#);

        let err = stub.run_codex(stub.codex("")).await.unwrap_err();

        assert!(matches!(err, ExecutorError::EmptyPrompt), "{err:?}");
        assert!(!stub.path("started").exists());
    }
}
