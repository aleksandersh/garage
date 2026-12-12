use garage_executor::{Line, Stream};
use serde_json::Value;

const MAX_TOOL_INPUT: usize = 200;

#[derive(Debug, Default)]
pub struct ClaudeProgress {
    structured_output: Option<Value>,
}

impl ClaudeProgress {
    pub fn read(&mut self, line: &Line) -> Vec<String> {
        if line.stream == Stream::Stderr {
            return non_blank(&line.text)
                .map(|text| format!("claude stderr: {text}"))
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
            _ => non_blank(&line.text)
                .map(|text| format!("claude: {text}"))
                .collect(),
        }
    }

    pub fn structured_output(self) -> Option<Value> {
        self.structured_output.filter(|value| !value.is_null())
    }
}

fn non_blank(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|line| !line.trim().is_empty())
}

fn assistant_lines(event: &serde_json::Map<String, Value>) -> Vec<String> {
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
                lines.extend(non_blank(text).map(|text| format!("claude: {text}")));
            }
            Some("tool_use") => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or("?");
                let input = block.get("input").map_or_else(String::new, |input| {
                    format!(" {}", shorten(&input.to_string()))
                });
                lines.push(format!("claude tool: {name}{input}"));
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

    fn read(progress: &mut ClaudeProgress, event: &Value) -> Vec<String> {
        progress.read(&stdout(&event.to_string()))
    }

    #[test]
    fn logs_text_messages_line_by_line_and_tool_calls() {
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
                "claude: Reading the PRD.",
                "claude: Then writing code.",
                r#"claude tool: Bash {"command":"ls"}"#,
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
        assert_eq!(lines, [format!("claude tool: Write {expected}...")]);
    }

    #[test]
    fn other_events_log_nothing() {
        let mut progress = ClaudeProgress::default();

        for event in [
            json!({"type": "system", "subtype": "init"}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "secret"}]}}),
            json!({"type": "result", "subtype": "success", "result": "Done."}),
        ] {
            assert_eq!(read(&mut progress, &event), Vec::<String>::new(), "{event}");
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
    fn plain_lines_and_stderr_are_logged_as_they_are() {
        let mut progress = ClaudeProgress::default();

        assert_eq!(progress.read(&stdout("hello")), ["claude: hello"]);
        assert_eq!(progress.read(&stdout("  ")), Vec::<String>::new());
        assert_eq!(progress.read(&stdout("[1, 2]")), ["claude: [1, 2]"]);
        assert_eq!(
            progress.read(&Line {
                stream: Stream::Stderr,
                text: "warning".to_owned(),
            }),
            ["claude stderr: warning"]
        );
    }
}
