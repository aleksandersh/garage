use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Model {
    #[default]
    ClaudeOpus4_6,
    ClaudeFable5_1,
    ClaudeOpus5_5,
    ClaudeSonnet5_5,
    ClaudeHaiku5_5,
}

impl Model {
    pub const ALL: [Model; 5] = [
        Model::ClaudeOpus4_6,
        Model::ClaudeFable5_1,
        Model::ClaudeOpus5_5,
        Model::ClaudeSonnet5_5,
        Model::ClaudeHaiku5_5,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Model::ClaudeOpus4_6 => "claude-opus-4-6",
            Model::ClaudeFable5_1 => "claude-fable-5-1",
            Model::ClaudeOpus5_5 => "claude-opus-5-5",
            Model::ClaudeSonnet5_5 => "claude-sonnet-5-5",
            Model::ClaudeHaiku5_5 => "claude-haiku-5-5",
        }
    }
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Model {
    type Err = ParseModelError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Model::ALL
            .into_iter()
            .find(|model| model.as_str() == s)
            .ok_or_else(|| ParseModelError(s.to_owned()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseModelError(pub String);

impl fmt::Display for ParseModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let allowed: Vec<&str> = Model::ALL.iter().map(|m| m.as_str()).collect();
        write!(
            f,
            "invalid model '{}': expected one of {}",
            self.0,
            allowed.join(", ")
        )
    }
}

impl std::error::Error for ParseModelError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_round_trips_through_strings() {
        for model in Model::ALL {
            assert_eq!(model.as_str().parse::<Model>(), Ok(model));
            assert_eq!(model.to_string(), model.as_str());
        }
    }

    #[test]
    fn unknown_model_lists_allowed_values() {
        let err = "gpt-4".parse::<Model>().unwrap_err();
        assert_eq!(err, ParseModelError("gpt-4".to_owned()));
        let message = err.to_string();
        assert!(message.contains("'gpt-4'"), "{message}");
        assert!(
            message.ends_with(&Model::ALL.map(Model::as_str).join(", ")),
            "{message}"
        );
    }

    #[test]
    fn model_parsing_is_exact_and_case_sensitive() {
        for model in [
            "CLAUDE-OPUS-4-6",
            "opus",
            "sonnet",
            "haiku",
            " claude-opus-4-6",
        ] {
            assert!(model.parse::<Model>().is_err(), "{model}");
        }
    }

    #[test]
    fn default_model_is_claude_opus_4_6() {
        assert_eq!(Model::default().as_str(), "claude-opus-4-6");
    }
}
