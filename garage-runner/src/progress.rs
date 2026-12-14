use std::collections::HashSet;

use garage_executor::{Line, Stream};
use serde_json::{Map, Value};

const MAX_TOOL_INPUT: usize = 200;
const CODEX_HIDDEN_ITEMS: [&str; 2] = ["reasoning", "todo_list"];
const CODEX_TOOL_DETAILS: [&str; 7] = [
    "id",
    "type",
    "status",
    "aggregated_output",
    "exit_code",
    "result",
    "error",
];

#[derive(Debug, PartialEq, Eq)]
pub enum Report {
    Message(String),
    Tool(String),
    Line(String),
}

#[derive(Debug)]
pub enum Progress {
    Claude(ClaudeProgress),
    Codex(CodexProgress),
}

impl Progress {
    pub fn read(&mut self, line: &Line) -> Vec<Report> {
        match self {
            Self::Claude(progress) => progress.read(line),
            Self::Codex(progress) => progress.read(line),
        }
    }
}

#[derive(Debug, Default)]
pub struct ClaudeProgress {
    structured_output: Option<Value>,
}

impl ClaudeProgress {
    pub fn read(&mut self, line: &Line) -> Vec<Report> {
        if line.stream == Stream::Stderr {
            return non_blank(&line.text)
                .map(|text| Report::Line(format!("claude stderr: {text}")))
                .collect();
        }
        match serde_json::from_str::<Value>(&line.text) {
            Ok(Value::Object(mut event)) => match event.get("type").and_then(Value::as_str) {
                Some("assistant") => assistant_lines(&event),
                Some("result") => {
                    self.structured_output = event.remove("structured_output");
                    Vec::new()
                }
                _ => Vec::new(),
            },
            _ => message(&line.text),
        }
    }

    pub fn structured_output(self) -> Option<Value> {
        self.structured_output.filter(|value| !value.is_null())
    }
}

#[derive(Debug, Default)]
pub struct CodexProgress {
    final_message: Option<String>,
    turn_error: Option<String>,
    started_tools: HashSet<String>,
}

impl CodexProgress {
    pub fn read(&mut self, line: &Line) -> Vec<Report> {
        if line.stream == Stream::Stderr {
            return non_blank(&line.text)
                .map(|text| Report::Line(format!("codex stderr: {text}")))
                .collect();
        }
        let Ok(Value::Object(event)) = serde_json::from_str::<Value>(&line.text) else {
            return message(&line.text);
        };
        let item = event.get("item").and_then(Value::as_object);
        match (event.get("type").and_then(Value::as_str), item) {
            (Some("item.started"), Some(item)) => self.started(item),
            (Some("item.completed"), Some(item)) => self.completed(item),
            (Some("turn.failed"), _) => {
                let error = event.get("error").map_or_else(String::new, error_message);
                self.turn_error = Some(error.clone());
                error_lines(&error)
            }
            (Some("error"), _) => error_lines(&error_message(&Value::Object(event))),
            _ => Vec::new(),
        }
    }

    pub fn turn_error(&self) -> Option<&str> {
        self.turn_error.as_deref()
    }

    pub fn final_message(self) -> Option<String> {
        self.final_message
    }

    fn started(&mut self, item: &Map<String, Value>) -> Vec<Report> {
        match item_type(item) {
            "agent_message" | "error" => Vec::new(),
            kind if CODEX_HIDDEN_ITEMS.contains(&kind) => Vec::new(),
            _ => {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    self.started_tools.insert(id.to_owned());
                }
                vec![tool_line(item)]
            }
        }
    }

    fn completed(&mut self, item: &Map<String, Value>) -> Vec<Report> {
        match item_type(item) {
            "agent_message" => {
                let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                self.final_message = Some(text.to_owned());
                message(text)
            }
            "error" => error_lines(&error_message(&Value::Object(item.clone()))),
            kind if CODEX_HIDDEN_ITEMS.contains(&kind) => Vec::new(),
            _ => {
                let started = item
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| self.started_tools.contains(id));
                if started {
                    Vec::new()
                } else {
                    vec![tool_line(item)]
                }
            }
        }
    }
}

fn item_type(item: &Map<String, Value>) -> &str {
    item.get("type").and_then(Value::as_str).unwrap_or("?")
}

fn tool_line(item: &Map<String, Value>) -> Report {
    let input: Map<String, Value> = item
        .iter()
        .filter(|(key, _)| !CODEX_TOOL_DETAILS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    Report::Tool(format!(
        "codex tool: {} {}",
        item_type(item),
        shorten(&Value::Object(input).to_string())
    ))
}

fn error_message(error: &Value) -> String {
    match error.get("message") {
        Some(Value::String(message)) => message.clone(),
        _ => error.to_string(),
    }
}

fn error_lines(message: &str) -> Vec<Report> {
    let lines: Vec<Report> = non_blank(message)
        .map(|text| Report::Line(format!("codex error: {text}")))
        .collect();
    if lines.is_empty() {
        vec![Report::Line("codex error".to_owned())]
    } else {
        lines
    }
}

fn message(text: &str) -> Vec<Report> {
    if text.trim().is_empty() {
        Vec::new()
    } else {
        vec![Report::Message(text.to_owned())]
    }
}

fn non_blank(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|line| !line.trim().is_empty())
}

fn assistant_lines(event: &serde_json::Map<String, Value>) -> Vec<Report> {
    let Some(content) = event
        .get("message")
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                lines.extend(message(text));
            }
            Some("tool_use") => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or("?");
                let input = block.get("input").map_or_else(String::new, |input| {
                    format!(" {}", shorten(&input.to_string()))
                });
                lines.push(Report::Tool(format!("claude tool: {name}{input}")));
            }
            _ => {}
        }
    }
    lines
}

fn shorten(text: &str) -> String {
    match text.char_indices().nth(MAX_TOOL_INPUT) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn stdout(text: &str) -> Line {
        Line {
            stream: Stream::Stdout,
            text: text.to_owned(),
        }
    }

    fn read(progress: &mut ClaudeProgress, event: &Value) -> Vec<Report> {
        progress.read(&stdout(&event.to_string()))
    }

    #[test]
    fn reports_text_messages_whole_and_tool_calls() {
        let mut progress = ClaudeProgress::default();

        let lines = read(
            &mut progress,
            &json!({
                "type": "assistant",
                "message": {"content": [
                    {"type": "text", "text": "Reading the PRD.\n\nThen writing code."},
                    {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}},
                    {"type": "thinking", "thinking": "hidden"},
                ]},
            }),
        );

        assert_eq!(
            lines,
            [
                Report::Message("Reading the PRD.\n\nThen writing code.".to_owned()),
                Report::Tool(r#"claude tool: Bash {"command":"ls"}"#.to_owned()),
            ]
        );
    }

    #[test]
    fn shortens_long_tool_input() {
        let mut progress = ClaudeProgress::default();
        let content = "x".repeat(500);

        let lines = read(
            &mut progress,
            &json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": "Write", "input": {"content": content}},
            ]}}),
        );

        let expected = format!("{{\"content\":\"{}", "x".repeat(MAX_TOOL_INPUT - 12));
        assert_eq!(
            lines,
            [Report::Tool(format!("claude tool: Write {expected}..."))]
        );
    }

    #[test]
    fn other_events_log_nothing() {
        let mut progress = ClaudeProgress::default();

        for event in [
            json!({"type": "system", "subtype": "init"}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "secret"}]}}),
            json!({"type": "result", "subtype": "success", "result": "Done."}),
        ] {
            assert_eq!(read(&mut progress, &event), [], "{event}");
        }
    }

    #[test]
    fn keeps_the_structured_output_of_the_final_result_event() {
        let mut progress = ClaudeProgress::default();

        read(
            &mut progress,
            &json!({"type": "result", "structured_output": {"result": "failed"}}),
        );
        read(
            &mut progress,
            &json!({"type": "result", "structured_output": {"result": "success"}}),
        );

        assert_eq!(
            progress.structured_output(),
            Some(json!({"result": "success"}))
        );
    }

    #[test]
    fn result_event_without_structured_output_leaves_none() {
        for event in [
            json!({"type": "result", "is_error": false, "result": "Done."}),
            json!({"type": "result", "structured_output": null}),
        ] {
            let mut progress = ClaudeProgress::default();
            read(
                &mut progress,
                &json!({"type": "result", "structured_output": {"result": "success"}}),
            );

            read(&mut progress, &event);

            assert_eq!(progress.structured_output(), None, "{event}");
        }
        assert_eq!(ClaudeProgress::default().structured_output(), None);
    }

    #[test]
    fn plain_lines_are_messages_and_stderr_lines_are_prefixed() {
        let mut progress = ClaudeProgress::default();

        assert_eq!(
            progress.read(&stdout("hello")),
            [Report::Message("hello".to_owned())]
        );
        assert_eq!(progress.read(&stdout("  ")), []);
        assert_eq!(
            progress.read(&stdout("[1, 2]")),
            [Report::Message("[1, 2]".to_owned())]
        );
        assert_eq!(
            progress.read(&Line {
                stream: Stream::Stderr,
                text: "warning".to_owned(),
            }),
            [Report::Line("claude stderr: warning".to_owned())]
        );
    }

    #[test]
    fn blank_text_messages_report_nothing() {
        let mut progress = ClaudeProgress::default();

        let lines = read(
            &mut progress,
            &json!({"type": "assistant", "message": {"content": [
                {"type": "text", "text": " \n\t\n"},
                {"type": "text", "text": ""},
            ]}}),
        );

        assert_eq!(lines, []);
    }

    fn codex(progress: &mut CodexProgress, event: &Value) -> Vec<Report> {
        progress.read(&stdout(&event.to_string()))
    }

    #[test]
    fn codex_messages_are_reported_whole_and_the_last_one_is_kept() {
        let mut progress = CodexProgress::default();

        let first = codex(
            &mut progress,
            &json!({"type": "item.completed", "item": {"id": "item_0", "type": "agent_message", "text": "Reading.\n\nDone soon."}}),
        );
        let last = codex(
            &mut progress,
            &json!({"type": "item.completed", "item": {"id": "item_3", "type": "agent_message", "text": "{\"result\":\"success\"}"}}),
        );

        assert_eq!(
            first,
            [Report::Message("Reading.\n\nDone soon.".to_owned())]
        );
        assert_eq!(
            last,
            [Report::Message(r#"{"result":"success"}"#.to_owned())]
        );
        assert_eq!(progress.turn_error(), None);
        assert_eq!(
            progress.final_message().as_deref(),
            Some(r#"{"result":"success"}"#)
        );
    }

    #[test]
    fn codex_tool_calls_are_logged_once_when_they_start() {
        let mut progress = CodexProgress::default();
        let command = json!({"id": "item_1", "type": "command_execution", "command": "bash -lc ls", "aggregated_output": "", "exit_code": null, "status": "in_progress"});

        let started = codex(
            &mut progress,
            &json!({"type": "item.started", "item": command}),
        );
        let completed = codex(
            &mut progress,
            &json!({"type": "item.completed", "item": {"id": "item_1", "type": "command_execution", "command": "bash -lc ls", "aggregated_output": "a\nb", "exit_code": 0, "status": "completed"}}),
        );
        let file_change = codex(
            &mut progress,
            &json!({"type": "item.completed", "item": {"id": "item_2", "type": "file_change", "changes": [{"path": "a.rs", "kind": "update"}], "status": "completed"}}),
        );

        assert_eq!(
            started,
            [Report::Tool(
                r#"codex tool: command_execution {"command":"bash -lc ls"}"#.to_owned()
            )]
        );
        assert_eq!(completed, []);
        assert_eq!(
            file_change,
            [Report::Tool(
                r#"codex tool: file_change {"changes":[{"kind":"update","path":"a.rs"}]}"#
                    .to_owned()
            )]
        );
    }

    #[test]
    fn codex_tool_input_is_shortened() {
        let mut progress = CodexProgress::default();
        let command = "x".repeat(500);

        let lines = codex(
            &mut progress,
            &json!({"type": "item.started", "item": {"id": "i", "type": "command_execution", "command": command}}),
        );

        let expected = format!("{{\"command\":\"{}", "x".repeat(MAX_TOOL_INPUT - 12));
        assert_eq!(
            lines,
            [Report::Tool(format!(
                "codex tool: command_execution {expected}..."
            ))]
        );
    }

    #[test]
    fn codex_errors_and_failed_turns_are_logged() {
        let mut progress = CodexProgress::default();

        let error = codex(
            &mut progress,
            &json!({"type": "error", "message": "stream disconnected"}),
        );
        let item = codex(
            &mut progress,
            &json!({"type": "item.completed", "item": {"id": "e", "type": "error", "message": "command failed"}}),
        );
        let failed = codex(
            &mut progress,
            &json!({"type": "turn.failed", "error": {"message": "model 'm9' is not supported"}}),
        );

        assert_eq!(
            error,
            [Report::Line("codex error: stream disconnected".to_owned())]
        );
        assert_eq!(
            item,
            [Report::Line("codex error: command failed".to_owned())]
        );
        assert_eq!(
            failed,
            [Report::Line(
                "codex error: model 'm9' is not supported".to_owned()
            )]
        );
        assert_eq!(progress.turn_error(), Some("model 'm9' is not supported"));
    }

    #[test]
    fn other_codex_events_log_nothing() {
        let mut progress = CodexProgress::default();

        for event in [
            json!({"type": "thread.started", "thread_id": "t"}),
            json!({"type": "turn.started"}),
            json!({"type": "turn.completed", "usage": {"input_tokens": 1}}),
            json!({"type": "item.completed", "item": {"id": "r", "type": "reasoning", "text": "hidden"}}),
            json!({"type": "item.started", "item": {"id": "t", "type": "todo_list", "items": []}}),
            json!({"type": "item.updated", "item": {"id": "t", "type": "todo_list", "items": []}}),
        ] {
            assert_eq!(codex(&mut progress, &event), [], "{event}");
        }
        assert_eq!(progress.turn_error(), None);
        assert_eq!(progress.final_message(), None);
    }

    #[test]
    fn plain_codex_lines_are_messages_and_stderr_lines_are_prefixed() {
        let mut progress = CodexProgress::default();

        assert_eq!(
            progress.read(&stdout("hello")),
            [Report::Message("hello".to_owned())]
        );
        assert_eq!(progress.read(&stdout(" ")), []);
        assert_eq!(
            progress.read(&Line {
                stream: Stream::Stderr,
                text: "Error: unknown model 'm9'\n\n  try again".to_owned(),
            }),
            [
                Report::Line("codex stderr: Error: unknown model 'm9'".to_owned()),
                Report::Line("codex stderr:   try again".to_owned()),
            ]
        );
    }

    #[test]
    fn blank_codex_messages_report_nothing_but_are_kept() {
        let mut progress = CodexProgress::default();

        let lines = codex(
            &mut progress,
            &json!({"type": "item.completed", "item": {"id": "m", "type": "agent_message", "text": "\n  \n"}}),
        );

        assert_eq!(lines, []);
        assert_eq!(progress.final_message().as_deref(), Some("\n  \n"));
    }

    #[test]
    fn progress_reads_with_the_executor_of_the_step() {
        let mut claude = Progress::Claude(ClaudeProgress::default());
        let mut codex = Progress::Codex(CodexProgress::default());

        assert_eq!(
            claude.read(&stdout("{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}}")),
            [Report::Message("hi".to_owned())]
        );
        assert_eq!(
            codex.read(&stdout(
                "{\"type\":\"item.started\",\"item\":{\"id\":\"1\",\"type\":\"web_search\"}}"
            )),
            [Report::Tool("codex tool: web_search {}".to_owned())]
        );
    }
}
