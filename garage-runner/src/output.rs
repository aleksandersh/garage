use garage_common::PropertyKey;
use garage_workflow::{OutputProperty, OutputType};
use serde_json::{Map, Value, json};

const RESULT_KEY: &str = "result";
const SUMMARY_KEY: &str = "summary";
const PROPERTIES_KEY: &str = "properties";
const SUCCESS: &str = "success";
const FAILED: &str = "failed";

#[derive(Debug, Clone, PartialEq)]
pub enum StepResult {
    Success(Vec<(PropertyKey, Value)>),
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StepOutput {
    pub result: StepResult,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Summary {
    Required,
    Optional,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutputError {
    #[error("stdout is not one JSON object: {0}")]
    NotJson(String),
    #[error("no structured output in the final result event")]
    NoStructuredOutput,
    #[error("no final message")]
    NoFinalMessage,
    #[error("final message is not one JSON object: {0}")]
    MessageNotJson(String),
    #[error("output must be a JSON object, got {0}")]
    NotObject(&'static str),
    #[error("'result' is required")]
    MissingResult,
    #[error("'result' must be 'success' or 'failed', got {0}")]
    InvalidResult(String),
    #[error("'summary' is required")]
    MissingSummary,
    #[error("'summary' must be a string, got {0}")]
    SummaryNotString(&'static str),
    #[error("unknown key '{0}', expected result, summary or properties")]
    UnknownKey(String),
    #[error("'properties' is required for a success result")]
    MissingProperties,
    #[error("'properties' must be an object, got {0}")]
    PropertiesNotObject(&'static str),
    #[error("property '{0}' is missing")]
    MissingProperty(String),
    #[error("property '{0}' is not declared")]
    UndeclaredProperty(String),
    #[error("property '{name}' must be {expected}, got {actual}")]
    WrongType {
        name: String,
        expected: &'static str,
        actual: &'static str,
    },
}

#[derive(Debug)]
enum Node<'a> {
    Leaf(&'a OutputProperty),
    Branch(Vec<(&'a str, Self)>),
}

impl<'a> Node<'a> {
    fn tree(declared: &'a [OutputProperty]) -> Vec<(&'a str, Self)> {
        let mut root = Vec::new();
        for property in declared {
            let key = property.key();
            let mut level = &mut root;
            for parent in key.parents() {
                let found = level.iter().position(|(name, _)| *name == parent.as_str());
                let index = found.unwrap_or_else(|| {
                    level.push((parent.as_str(), Self::Branch(Vec::new())));
                    level.len() - 1
                });
                let Self::Branch(children) = &mut level[index].1 else {
                    unreachable!("validated output properties never nest under a value");
                };
                level = children;
            }
            level.push((key.name(), Self::Leaf(property)));
        }
        root
    }

    fn schema(&self) -> Value {
        match self {
            Self::Leaf(property) => {
                let mut schema = Map::new();
                schema.insert("type".to_owned(), json!(property.output_type().to_string()));
                if let Some(description) = property.description() {
                    schema.insert("description".to_owned(), json!(description));
                }
                Value::Object(schema)
            }
            Self::Branch(children) => object_schema(children, None),
        }
    }
}

fn object_schema(children: &[(&str, Node<'_>)], description: Option<&str>) -> Value {
    let properties: Map<String, Value> = children
        .iter()
        .map(|(name, node)| ((*name).to_owned(), node.schema()))
        .collect();
    let required: Vec<&str> = children.iter().map(|(name, _)| *name).collect();
    let mut schema = json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    });
    if let Some(description) = description {
        schema["description"] = json!(description);
    }
    schema
}

pub fn schema(declared: &[OutputProperty]) -> Value {
    json!({
        "type": "object",
        "properties": {
            RESULT_KEY: {
                "type": "string",
                "enum": [SUCCESS, FAILED],
                "description": "'success' when the step's work is done, 'failed' when it cannot be done",
            },
            SUMMARY_KEY: {
                "type": "string",
                "description": "What the step did, or why it failed",
            },
            PROPERTIES_KEY: object_schema(
                &Node::tree(declared),
                Some("Properties the step returns, required for a success result"),
            ),
        },
        "required": [RESULT_KEY, SUMMARY_KEY],
        "additionalProperties": false,
    })
}

pub fn strict_schema(declared: &[OutputProperty]) -> Value {
    let mut schema = schema(declared);
    schema["required"] = json!([RESULT_KEY, SUMMARY_KEY, PROPERTIES_KEY]);
    schema["properties"][PROPERTIES_KEY]["description"] =
        json!("Properties the step returns, ignored for a failed result");
    schema
}

pub fn from_message(
    message: Option<&str>,
    declared: &[OutputProperty],
) -> Result<StepOutput, OutputError> {
    let message = message.ok_or(OutputError::NoFinalMessage)?;
    let value: Value = serde_json::from_str(message)
        .map_err(|err| OutputError::MessageNotJson(err.to_string()))?;
    from_value(value, declared, Summary::Required)
}

pub fn from_stdout(stdout: &[u8], declared: &[OutputProperty]) -> Result<StepOutput, OutputError> {
    let value: Value =
        serde_json::from_slice(stdout).map_err(|err| OutputError::NotJson(err.to_string()))?;
    from_value(value, declared, Summary::Optional)
}

pub fn from_value(
    value: Value,
    declared: &[OutputProperty],
    summary: Summary,
) -> Result<StepOutput, OutputError> {
    let Value::Object(mut object) = value else {
        return Err(OutputError::NotObject(json_type(&value)));
    };
    if let Some(key) = object
        .keys()
        .find(|key| ![RESULT_KEY, SUMMARY_KEY, PROPERTIES_KEY].contains(&key.as_str()))
    {
        return Err(OutputError::UnknownKey(key.clone()));
    }
    let succeeded = match object.get(RESULT_KEY) {
        None => return Err(OutputError::MissingResult),
        Some(Value::String(result)) if result == SUCCESS => true,
        Some(Value::String(result)) if result == FAILED => false,
        Some(other) => return Err(OutputError::InvalidResult(other.to_string())),
    };
    let summary = match (object.remove(SUMMARY_KEY), summary) {
        (None, Summary::Required) => return Err(OutputError::MissingSummary),
        (None, Summary::Optional) => None,
        (Some(Value::String(summary)), _) => Some(summary),
        (Some(other), _) => return Err(OutputError::SummaryNotString(json_type(&other))),
    };
    if !succeeded {
        return Ok(StepOutput {
            result: StepResult::Failed,
            summary,
        });
    }
    let properties = match object.remove(PROPERTIES_KEY) {
        None => return Err(OutputError::MissingProperties),
        Some(Value::Object(properties)) => properties,
        Some(other) => return Err(OutputError::PropertiesNotObject(json_type(&other))),
    };
    let mut values = Vec::with_capacity(declared.len());
    check_level(&Node::tree(declared), properties, "", &mut values)?;
    let mut ordered = Vec::with_capacity(declared.len());
    for property in declared {
        let index = values
            .iter()
            .position(|(key, _)| key == property.key())
            .expect("every declared property was checked");
        ordered.push(values.swap_remove(index));
    }
    Ok(StepOutput {
        result: StepResult::Success(ordered),
        summary,
    })
}

fn check_level(
    level: &[(&str, Node<'_>)],
    mut object: Map<String, Value>,
    prefix: &str,
    values: &mut Vec<(PropertyKey, Value)>,
) -> Result<(), OutputError> {
    for (name, node) in level {
        let path = format!("{prefix}{name}");
        let value = object
            .remove(*name)
            .ok_or_else(|| OutputError::MissingProperty(path.clone()))?;
        match node {
            Node::Leaf(property) => {
                let expected = property.output_type();
                if !has_type(&value, expected) {
                    return Err(OutputError::WrongType {
                        name: path,
                        expected: type_name(expected),
                        actual: json_type(&value),
                    });
                }
                values.push((property.key().clone(), value));
            }
            Node::Branch(children) => {
                let Value::Object(nested) = value else {
                    return Err(OutputError::WrongType {
                        name: path,
                        expected: "an object",
                        actual: json_type(&value),
                    });
                };
                check_level(children, nested, &format!("{path}."), values)?;
            }
        }
    }
    match object.keys().next() {
        Some(key) => Err(OutputError::UndeclaredProperty(format!("{prefix}{key}"))),
        None => Ok(()),
    }
}

fn has_type(value: &Value, expected: OutputType) -> bool {
    match expected {
        OutputType::String => value.is_string(),
        OutputType::Boolean => value.is_boolean(),
        OutputType::Number => value.is_number(),
    }
}

fn type_name(output_type: OutputType) -> &'static str {
    match output_type {
        OutputType::String => "a string",
        OutputType::Boolean => "a boolean",
        OutputType::Number => "a number",
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use garage_workflow::Workflow;

    use super::*;

    fn declared(outputs: &str) -> Vec<OutputProperty> {
        let toml =
            format!("[[steps]]\nname = \"s\"\noutput_properties = {outputs}\ncmd.cmd = \"x\"\n");
        Workflow::from_toml_str(&toml)
            .unwrap()
            .step("s")
            .unwrap()
            .output_properties()
            .to_vec()
    }

    fn review() -> Vec<OutputProperty> {
        declared(
            r#"[
    { name = "git_target_branch", description = "Branch the pull request is merged into" },
    { name = "review.has_issues", type = "boolean", description = "Whether the review found blocking issues" },
    { name = "count", type = "number" },
    "review.notes",
]"#,
        )
    }

    fn key(text: &str) -> PropertyKey {
        text.parse().unwrap()
    }

    fn cmd(stdout: &str, declared: &[OutputProperty]) -> Result<StepOutput, OutputError> {
        from_stdout(stdout.as_bytes(), declared)
    }

    #[test]
    fn schema_requires_result_and_summary_and_every_declared_property() {
        let schema = schema(&declared(
            r#"[{ name = "git_target_branch", description = "Branch the pull request is merged into" }]"#,
        ));

        assert_eq!(
            schema,
            json!({
                "type": "object",
                "properties": {
                    "result": {
                        "type": "string",
                        "enum": ["success", "failed"],
                        "description": "'success' when the step's work is done, 'failed' when it cannot be done",
                    },
                    "summary": {
                        "type": "string",
                        "description": "What the step did, or why it failed",
                    },
                    "properties": {
                        "type": "object",
                        "description": "Properties the step returns, required for a success result",
                        "properties": {
                            "git_target_branch": {
                                "type": "string",
                                "description": "Branch the pull request is merged into",
                            },
                        },
                        "required": ["git_target_branch"],
                        "additionalProperties": false,
                    },
                },
                "required": ["result", "summary"],
                "additionalProperties": false,
            })
        );
    }

    #[test]
    fn schema_nests_dotted_names_and_keeps_declared_types() {
        let schema = schema(&review());

        assert_eq!(
            schema["properties"]["properties"]["properties"],
            json!({
                "git_target_branch": {
                    "type": "string",
                    "description": "Branch the pull request is merged into",
                },
                "review": {
                    "type": "object",
                    "properties": {
                        "has_issues": {
                            "type": "boolean",
                            "description": "Whether the review found blocking issues",
                        },
                        "notes": {"type": "string"},
                    },
                    "required": ["has_issues", "notes"],
                    "additionalProperties": false,
                },
                "count": {"type": "number"},
            })
        );
        assert_eq!(
            schema["properties"]["properties"]["required"],
            json!(["git_target_branch", "review", "count"])
        );
    }

    #[test]
    fn schema_has_no_top_level_combinators() {
        let schema = schema(&review());

        for combinator in ["oneOf", "anyOf", "allOf"] {
            assert!(schema.get(combinator).is_none(), "{combinator}");
        }
    }

    #[test]
    fn success_returns_declared_properties_in_declared_order() {
        let output = cmd(
            r#"{"result": "success", "summary": "Done.", "properties": {"count": 3, "review": {"notes": "ok", "has_issues": true}, "git_target_branch": "release/1.2"}}"#,
            &review(),
        );

        assert_eq!(
            output,
            Ok(StepOutput {
                result: StepResult::Success(vec![
                    (key("git_target_branch"), json!("release/1.2")),
                    (key("review.has_issues"), json!(true)),
                    (key("count"), json!(3)),
                    (key("review.notes"), json!("ok")),
                ]),
                summary: Some("Done.".to_owned()),
            })
        );
    }

    #[test]
    fn numbers_are_kept_as_returned() {
        let declared = declared(r#"[{ name = "count", type = "number" }]"#);
        for (text, expected) in [
            ("3", json!(3)),
            ("2.5", json!(2.5)),
            ("-1e3", json!(-1000.0)),
        ] {
            let output = cmd(
                &format!(r#"{{"result": "success", "properties": {{"count": {text}}}}}"#),
                &declared,
            )
            .unwrap();

            assert_eq!(
                output.result,
                StepResult::Success(vec![(key("count"), expected.clone())]),
                "{text}"
            );
            let StepResult::Success(values) = output.result else {
                unreachable!()
            };
            assert_eq!(values[0].1.to_string(), expected.to_string(), "{text}");
        }
    }

    #[test]
    fn cmd_summary_is_optional() {
        let output = cmd(
            r#"{"result":"success","properties":{"git_target_branch":"main"}}"#,
            &declared(r#"["git_target_branch"]"#),
        );

        assert_eq!(
            output,
            Ok(StepOutput {
                result: StepResult::Success(vec![(key("git_target_branch"), json!("main"))]),
                summary: None,
            })
        );
    }

    #[test]
    fn claude_summary_is_required() {
        let declared = declared(r#"["git_target_branch"]"#);

        assert_eq!(
            from_value(
                json!({"result": "success", "properties": {"git_target_branch": "main"}}),
                &declared,
                Summary::Required
            ),
            Err(OutputError::MissingSummary)
        );
        assert!(
            from_value(
                json!({"result": "success", "summary": "s", "properties": {"git_target_branch": "main"}}),
                &declared,
                Summary::Required
            )
            .is_ok()
        );
    }

    #[test]
    fn failed_result_may_omit_properties_and_returns_none() {
        let declared = declared(r#"["git_target_branch"]"#);
        for stdout in [
            r#"{"result": "failed", "summary": "The pull request does not exist."}"#,
            r#"{"result": "failed", "summary": "The pull request does not exist.", "properties": {"git_target_branch": "main"}}"#,
        ] {
            assert_eq!(
                cmd(stdout, &declared),
                Ok(StepOutput {
                    result: StepResult::Failed,
                    summary: Some("The pull request does not exist.".to_owned()),
                }),
                "{stdout}"
            );
        }
    }

    #[test]
    fn whitespace_around_the_object_is_ignored() {
        let output = cmd(
            "\n\n  \n{\"result\":\"success\",\"properties\":{\"git_target_branch\":\"main\"}}\n   ",
            &declared(r#"["git_target_branch"]"#),
        );

        assert!(output.is_ok(), "{output:?}");
    }

    #[test]
    fn stdout_that_is_not_one_json_object_is_invalid() {
        let declared = declared(r#"["git_target_branch"]"#);
        let object = r#"{"result":"success","properties":{"git_target_branch":"main"}}"#;
        for stdout in [
            String::new(),
            "not json".to_owned(),
            format!("[{object}]"),
            format!("{object}\n{object}"),
            format!("checking out\n{object}"),
            "\"success\"".to_owned(),
        ] {
            let err = cmd(&stdout, &declared).unwrap_err();

            assert!(
                matches!(err, OutputError::NotJson(_) | OutputError::NotObject(_)),
                "{stdout:?}: {err:?}"
            );
        }
        assert_eq!(
            cmd(&format!("[{object}]"), &declared),
            Err(OutputError::NotObject("an array"))
        );
        assert!(
            cmd("", &declared)
                .unwrap_err()
                .to_string()
                .starts_with("stdout is not one JSON object: "),
        );
    }

    #[test]
    fn success_must_match_the_declaration() {
        let declared = review();
        let cases = [
            (
                json!({"result": "success", "properties": {"git_target_branch": "m", "review": {"has_issues": true, "notes": "n"}}}),
                OutputError::MissingProperty("count".to_owned()),
            ),
            (
                json!({"result": "success", "properties": {"git_target_branch": "m", "review": {"has_issues": true}, "count": 1}}),
                OutputError::MissingProperty("review.notes".to_owned()),
            ),
            (
                json!({"result": "success", "properties": {"git_target_branch": "m", "review": {"has_issues": true, "notes": "n"}, "count": 1, "extra": 1}}),
                OutputError::UndeclaredProperty("extra".to_owned()),
            ),
            (
                json!({"result": "success", "properties": {"git_target_branch": "m", "review": {"has_issues": true, "notes": "n", "x": 1}, "count": 1}}),
                OutputError::UndeclaredProperty("review.x".to_owned()),
            ),
            (
                json!({"result": "success", "properties": {"git_target_branch": "m", "review": {"has_issues": "true", "notes": "n"}, "count": 1}}),
                OutputError::WrongType {
                    name: "review.has_issues".to_owned(),
                    expected: "a boolean",
                    actual: "a string",
                },
            ),
            (
                json!({"result": "success", "properties": {"git_target_branch": "m", "review": {"has_issues": true, "notes": "n"}, "count": "3"}}),
                OutputError::WrongType {
                    name: "count".to_owned(),
                    expected: "a number",
                    actual: "a string",
                },
            ),
            (
                json!({"result": "success", "properties": {"git_target_branch": 5, "review": {"has_issues": true, "notes": "n"}, "count": 1}}),
                OutputError::WrongType {
                    name: "git_target_branch".to_owned(),
                    expected: "a string",
                    actual: "a number",
                },
            ),
            (
                json!({"result": "success", "properties": {"git_target_branch": "m", "review": "x", "count": 1}}),
                OutputError::WrongType {
                    name: "review".to_owned(),
                    expected: "an object",
                    actual: "a string",
                },
            ),
            (
                json!({"result": "success", "properties": {"git_target_branch": null, "review": {"has_issues": true, "notes": "n"}, "count": 1}}),
                OutputError::WrongType {
                    name: "git_target_branch".to_owned(),
                    expected: "a string",
                    actual: "null",
                },
            ),
            (json!({"result": "success"}), OutputError::MissingProperties),
            (
                json!({"result": "success", "properties": [1]}),
                OutputError::PropertiesNotObject("an array"),
            ),
            (json!({"summary": "s"}), OutputError::MissingResult),
            (
                json!({"result": "done"}),
                OutputError::InvalidResult("\"done\"".to_owned()),
            ),
            (
                json!({"result": true}),
                OutputError::InvalidResult("true".to_owned()),
            ),
            (
                json!({"result": "failed", "summary": 1}),
                OutputError::SummaryNotString("a number"),
            ),
            (
                json!({"result": "failed", "notes": "x"}),
                OutputError::UnknownKey("notes".to_owned()),
            ),
        ];

        for (value, expected) in cases {
            assert_eq!(
                from_value(value.clone(), &declared, Summary::Optional),
                Err(expected),
                "{value}"
            );
        }
    }

    #[test]
    fn errors_name_the_offending_property() {
        let messages = [
            (
                OutputError::MissingProperty("count".to_owned()),
                "property 'count' is missing",
            ),
            (
                OutputError::UndeclaredProperty("review.x".to_owned()),
                "property 'review.x' is not declared",
            ),
            (
                OutputError::WrongType {
                    name: "review.has_issues".to_owned(),
                    expected: "a boolean",
                    actual: "a string",
                },
                "property 'review.has_issues' must be a boolean, got a string",
            ),
            (
                OutputError::NoStructuredOutput,
                "no structured output in the final result event",
            ),
        ];

        for (error, message) in messages {
            assert_eq!(error.to_string(), message);
        }
    }

    fn every_object_requires_all_its_keys(schema: &Value, path: &str) {
        let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
            return;
        };
        let mut required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap_or_else(|| panic!("{path} has no required list"))
            .iter()
            .map(|key| key.as_str().unwrap())
            .collect();
        let mut keys: Vec<&str> = properties.keys().map(String::as_str).collect();
        required.sort_unstable();
        keys.sort_unstable();
        assert_eq!(required, keys, "{path}");
        assert_eq!(schema["additionalProperties"], json!(false), "{path}");
        for (key, child) in properties {
            every_object_requires_all_its_keys(child, &format!("{path}.{key}"));
        }
    }

    #[test]
    fn strict_schema_requires_every_key_of_every_object() {
        for declared in [declared(r#"["commit_sha"]"#), review()] {
            let schema = strict_schema(&declared);

            every_object_requires_all_its_keys(&schema, "$");
            assert_eq!(
                schema["required"],
                json!(["result", "summary", "properties"])
            );
        }
        let schema = strict_schema(&declared(r#"["commit_sha"]"#));
        assert_eq!(
            schema["properties"]["properties"]["properties"],
            json!({"commit_sha": {"type": "string"}})
        );
        assert_eq!(
            schema["properties"]["result"],
            self::schema(&declared(r#"["commit_sha"]"#))["properties"]["result"]
        );
    }

    #[test]
    fn final_message_holds_the_output_object() {
        let declared = declared(r#"["commit_sha"]"#);

        assert_eq!(
            from_message(
                Some(
                    r#"{"result": "success", "summary": "Done", "properties": {"commit_sha": "abc"}}"#
                ),
                &declared
            ),
            Ok(StepOutput {
                result: StepResult::Success(vec![(key("commit_sha"), json!("abc"))]),
                summary: Some("Done".to_owned()),
            })
        );
        assert_eq!(
            from_message(
                Some(r#"{"result": "failed", "summary": "No", "properties": {"commit_sha": "x"}}"#),
                &declared
            ),
            Ok(StepOutput {
                result: StepResult::Failed,
                summary: Some("No".to_owned()),
            })
        );
    }

    #[test]
    fn missing_or_invalid_final_messages_are_invalid_output() {
        let declared = declared(r#"["commit_sha"]"#);

        assert_eq!(
            from_message(None, &declared),
            Err(OutputError::NoFinalMessage)
        );
        assert!(matches!(
            from_message(Some("Done, committed abc."), &declared),
            Err(OutputError::MessageNotJson(_))
        ));
        assert_eq!(
            from_message(
                Some(r#"{"result": "success", "properties": {"commit_sha": "abc"}}"#),
                &declared
            ),
            Err(OutputError::MissingSummary)
        );
        assert_eq!(
            from_message(Some("[1]"), &declared),
            Err(OutputError::NotObject("an array"))
        );
        assert_eq!(OutputError::NoFinalMessage.to_string(), "no final message");
    }
}
