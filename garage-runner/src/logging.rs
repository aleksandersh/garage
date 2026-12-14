use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use flexi_logger::writers::{ArcFileLogWriter, FileLogWriter, FileLogWriterHandle};
use flexi_logger::{Cleanup, Criterion, FileSpec, FlexiLoggerError, Naming};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Metadata, Span, Subscriber};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

pub const TOOL_TARGET: &str = "garage::tool";
pub const CMD_STDOUT_TARGET: &str = "garage::cmd::stdout";
pub const CMD_STDERR_TARGET: &str = "garage::cmd::stderr";

const TASK_ID: &str = "task_id";
const MESSAGE: &str = "message";
const ROTATION_SIZE: u64 = 10 * 1024 * 1024;
const DIMMED: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogConfig {
    pub dir: Option<PathBuf>,
}

pub fn task_span(task_id: i64) -> Span {
    tracing::info_span!("task", task_id)
}

pub fn block(header: &str, text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let first = lines.iter().position(|line| !line.trim().is_empty())?;
    let last = lines.iter().rposition(|line| !line.trim().is_empty())?;
    Some(format!("{header}\n\n{}\n", lines[first..=last].join("\n")))
}

pub fn terminal_layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    tracing_subscriber::fmt::layer()
        .event_format(LineFormat)
        .with_writer(TerminalWriter)
        .with_filter(filter_fn(|metadata| metadata.target() != TOOL_TARGET))
}

pub fn task_log_layer(config: &LogConfig) -> Option<TaskLogLayer> {
    let dir = config.dir.as_deref()?;
    Some(TaskLogLayer::new(
        std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned()),
    ))
}

fn is_raw(metadata: &Metadata<'_>) -> bool {
    matches!(metadata.target(), CMD_STDOUT_TARGET | CMD_STDERR_TARGET)
}

fn write_line(writer: &mut Writer<'_>, event: &Event<'_>) -> fmt::Result {
    let message = Fields::of_event(event).message;
    if is_raw(event.metadata()) {
        return writer.write_str(&message);
    }
    if writer.has_ansi_escapes() {
        writer.write_str(DIMMED)?;
        SystemTime.format_time(writer)?;
        writer.write_str(RESET)?;
    } else {
        SystemTime.format_time(writer)?;
    }
    writeln!(writer, " {message}")
}

struct LineFormat;

impl<S, N> FormatEvent<S, N> for LineFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        write_line(&mut writer, event)
    }
}

struct TerminalWriter;

enum TerminalStream {
    Stdout,
    Stderr,
}

impl io::Write for TerminalStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Stdout => {
                let mut stdout = io::stdout().lock();
                stdout.write_all(buf)?;
                stdout.flush()?;
            }
            Self::Stderr => io::stderr().lock().write_all(buf)?,
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout => io::stdout().flush(),
            Self::Stderr => io::stderr().flush(),
        }
    }
}

impl<'a> MakeWriter<'a> for TerminalWriter {
    type Writer = TerminalStream;

    fn make_writer(&'a self) -> Self::Writer {
        TerminalStream::Stderr
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Self::Writer {
        if meta.target() == CMD_STDOUT_TARGET {
            TerminalStream::Stdout
        } else {
            TerminalStream::Stderr
        }
    }
}

#[derive(Default)]
struct Fields {
    task_id: Option<i64>,
    message: String,
}

impl Fields {
    fn of_event(event: &Event<'_>) -> Self {
        let mut fields = Self::default();
        event.record(&mut fields);
        fields
    }

    fn of_span(attrs: &Attributes<'_>) -> Self {
        let mut fields = Self::default();
        attrs.record(&mut fields);
        fields
    }
}

impl Visit for Fields {
    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == TASK_ID {
            self.task_id = Some(value);
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == TASK_ID {
            self.task_id = i64::try_from(value).ok();
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            TASK_ID => self.task_id = value.parse().ok(),
            MESSAGE => value.clone_into(&mut self.message),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        match field.name() {
            TASK_ID => self.task_id = format!("{value:?}").parse().ok(),
            MESSAGE => self.message = format!("{value:?}"),
            _ => {}
        }
    }
}

struct TaskSpan(i64);

pub struct TaskLogLayer {
    dir: PathBuf,
    logs: Mutex<HashMap<i64, TaskLog>>,
}

#[derive(Default)]
struct TaskLog {
    spans: usize,
    file: Option<TaskFile>,
}

enum TaskFile {
    Open {
        writer: ArcFileLogWriter,
        _handle: FileLogWriterHandle,
    },
    Unavailable,
}

impl TaskLogLayer {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            logs: Mutex::new(HashMap::new()),
        }
    }

    fn logs(&self) -> MutexGuard<'_, HashMap<i64, TaskLog>> {
        self.logs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn open(&self, task_id: i64) -> Result<TaskFile, FlexiLoggerError> {
        let (writer, handle) = FileLogWriter::builder(
            FileSpec::default()
                .directory(&self.dir)
                .basename(task_id.to_string())
                .suppress_timestamp(),
        )
        .rotate(
            Criterion::Size(ROTATION_SIZE),
            Naming::NumbersDirect,
            Cleanup::Never,
        )
        .append()
        .try_build_with_handle()?;
        Ok(TaskFile::Open {
            writer,
            _handle: handle,
        })
    }

    fn write(&self, task_id: i64, line: &str) {
        let mut logs = self.logs();
        let log = logs.entry(task_id).or_default();
        let file = log.file.get_or_insert_with(|| {
            self.open(task_id).unwrap_or_else(|err| {
                report_failure(task_id, &self.dir, &err);
                TaskFile::Unavailable
            })
        });
        if let TaskFile::Open { writer, .. } = file
            && let Err(err) = writer.write_all(line.as_bytes())
        {
            report_failure(task_id, &self.dir, &err);
            *file = TaskFile::Unavailable;
        }
        if log.spans == 0 {
            logs.remove(&task_id);
        }
    }

    fn task_of<S>(event: &Event<'_>, fields: &Fields, ctx: &Context<'_, S>) -> Option<i64>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        fields.task_id.or_else(|| {
            ctx.event_scope(event)?
                .find_map(|span| span.extensions().get::<TaskSpan>().map(|task| task.0))
        })
    }
}

fn report_failure(task_id: i64, dir: &Path, err: &dyn fmt::Display) {
    let mut line = String::new();
    let mut writer = Writer::new(&mut line);
    let _ = SystemTime.format_time(&mut writer);
    let _ = writeln!(
        line,
        " task {task_id}: failed to write the log file in '{}': {err}",
        dir.display()
    );
    let _ = io::stderr().lock().write_all(line.as_bytes());
}

impl<S> Layer<S> for TaskLogLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(task_id) = Fields::of_span(attrs).task_id else {
            return;
        };
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(TaskSpan(task_id));
        }
        let mut logs = self.logs();
        logs.entry(task_id).or_default().spans += 1;
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let fields = Fields::of_event(event);
        let Some(task_id) = Self::task_of(event, &fields, &ctx) else {
            return;
        };
        let mut line = String::new();
        if write_line(&mut Writer::new(&mut line), event).is_err() {
            return;
        }
        if is_raw(event.metadata()) && !line.ends_with('\n') {
            line.push('\n');
        }
        self.write(task_id, &line);
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(task_id) = ctx
            .span(&id)
            .and_then(|span| span.extensions().get::<TaskSpan>().map(|task| task.0))
        else {
            return;
        };
        let mut logs = self.logs();
        if let Some(log) = logs.get_mut(&task_id) {
            log.spans = log.spans.saturating_sub(1);
            if log.spans == 0 {
                logs.remove(&task_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;
    use tracing::info;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    fn with_task_logs(dir: &Path, log: impl FnOnce()) {
        let layer = task_log_layer(&LogConfig {
            dir: Some(dir.to_owned()),
        });
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), log);
    }

    fn read(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(name)).unwrap_or_default()
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn without_timestamps(text: &str) -> String {
        text.lines()
            .map(|line| match line.split_once("Z ") {
                Some((stamp, rest)) if stamp.starts_with("20") => rest,
                _ => line,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn block_keeps_the_text_between_its_first_and_last_non_blank_lines() {
        assert_eq!(
            block("task 1: step 's'", "\n \nLine one.\n\n  Line two.  \n\t\n").as_deref(),
            Some("task 1: step 's'\n\nLine one.\n\n  Line two.  \n")
        );
        assert_eq!(
            block("task 1: step 's' summary", "Done.").as_deref(),
            Some("task 1: step 's' summary\n\nDone.\n")
        );
    }

    #[test]
    fn blank_text_makes_no_block() {
        for text in ["", " ", "\n\t\n  "] {
            assert_eq!(block("task 1: step 's'", text), None, "{text:?}");
        }
    }

    #[test]
    fn writes_the_lines_of_each_task_to_its_own_numbered_file() {
        let dir = TempDir::new().unwrap();
        let logs = dir.path().join("a/b");

        with_task_logs(&logs, || {
            info!("server started");
            task_span(7).in_scope(|| {
                info!("task 7: started");
                info!(target: TOOL_TARGET, "task 7: step 's' claude tool: Bash");
                task_span(8).in_scope(|| info!("task 8: started"));
                info!(target: CMD_STDOUT_TARGET, "out");
                info!(target: CMD_STDERR_TARGET, "err\n");
            });
            info!(task_id = 9, "task 9: crashed");
        });

        assert_eq!(
            files(&logs),
            ["7_r00000.log", "8_r00000.log", "9_r00000.log"]
        );
        assert_eq!(
            without_timestamps(&read(&logs, "7_r00000.log")),
            "task 7: started\ntask 7: step 's' claude tool: Bash\nout\nerr"
        );
        assert_eq!(
            without_timestamps(&read(&logs, "8_r00000.log")),
            "task 8: started"
        );
        assert_eq!(
            without_timestamps(&read(&logs, "9_r00000.log")),
            "task 9: crashed"
        );
    }

    #[test]
    fn lines_start_with_the_timestamp_without_ansi_escapes() {
        let dir = TempDir::new().unwrap();

        with_task_logs(dir.path(), || {
            task_span(1).in_scope(|| info!("task 1: started"));
        });

        let line = read(dir.path(), "1_r00000.log");
        let (stamp, message) = line.split_once(' ').unwrap();
        assert!(
            chrono::DateTime::parse_from_rfc3339(stamp).is_ok(),
            "{line}"
        );
        assert_eq!(message, "task 1: started\n");
        assert!(!line.contains('\x1b'), "{line:?}");
    }

    #[test]
    fn a_block_is_never_split_and_the_next_line_goes_to_the_next_file() {
        let dir = TempDir::new().unwrap();
        let almost_full = "x".repeat(usize::try_from(ROTATION_SIZE).unwrap() - 3);
        fs::write(dir.path().join("5_r00000.log"), &almost_full).unwrap();
        let message = block("task 5: step 's'", "Line one.\nLine two.").unwrap();

        with_task_logs(dir.path(), || {
            task_span(5).in_scope(|| {
                info!("{message}");
                info!("task 5: step 's' finished: success");
            });
        });

        let first = read(dir.path(), "5_r00000.log");
        assert_eq!(
            without_timestamps(first.strip_prefix(&almost_full).unwrap()),
            "task 5: step 's'\n\nLine one.\nLine two.\n"
        );
        assert_eq!(
            without_timestamps(&read(dir.path(), "5_r00001.log")),
            "task 5: step 's' finished: success"
        );
    }

    #[test]
    fn appends_to_the_file_with_the_highest_number() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("3_r00000.log"), "zero\n").unwrap();
        fs::write(dir.path().join("3_r00001.log"), "one\n").unwrap();

        with_task_logs(dir.path(), || {
            task_span(3).in_scope(|| info!("task 3: started"));
        });
        with_task_logs(dir.path(), || {
            task_span(3).in_scope(|| info!("task 3: started again"));
        });

        assert_eq!(read(dir.path(), "3_r00000.log"), "zero\n");
        assert_eq!(
            without_timestamps(&read(dir.path(), "3_r00001.log")),
            "one\ntask 3: started\ntask 3: started again"
        );
        assert_eq!(files(dir.path()), ["3_r00000.log", "3_r00001.log"]);
    }

    #[test]
    fn no_dir_makes_no_layer() {
        assert!(task_log_layer(&LogConfig { dir: None }).is_none());
    }
}
