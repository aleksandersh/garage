use std::fmt;
use std::str::FromStr;

use crate::named_enum::{self, NamedEnum, ParseNamedEnumError};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Model {
    ClaudeOpus4_6,
    ClaudeFable5_1,
    #[default]
    ClaudeOpus5_5,
    ClaudeSonnet5_5,
    ClaudeHaiku5_5,
    ClaudeFable5_2,
}

impl NamedEnum for Model {
    const ALL: &[Self] = &[
        Self::ClaudeOpus4_6,
        Self::ClaudeFable5_1,
        Self::ClaudeOpus5_5,
        Self::ClaudeSonnet5_5,
        Self::ClaudeHaiku5_5,
        Self::ClaudeFable5_2,
    ];
    const KIND: &str = "model";

    fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeOpus4_6 => "claude-opus-4-6",
            Self::ClaudeFable5_1 => "claude-fable-5-1",
            Self::ClaudeOpus5_5 => "claude-opus-5-5",
            Self::ClaudeSonnet5_5 => "claude-sonnet-5-5",
            Self::ClaudeHaiku5_5 => "claude-haiku-5-5",
            Self::ClaudeFable5_2 => "claude-fable-5-2",
        }
    }
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Model {
    type Err = ParseNamedEnumError<Self>;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        named_enum::parse_named_enum(s)
    }
}

pub type ParseModelError = ParseNamedEnumError<Model>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_round_trips_through_strings() {
        for &model in Model::ALL {
            assert_eq!(model.as_str().parse::<Model>(), Ok(model));
            assert_eq!(model.to_string(), model.as_str());
        }
    }

    #[test]
    fn unknown_model_lists_allowed_values() {
        let err = "gpt-4".parse::<Model>().unwrap_err();
        assert_eq!(err, ParseModelError::new("gpt-4".to_owned()));
        let message = err.to_string();
        assert!(message.contains("'gpt-4'"), "{message}");
        let all: Vec<&str> = Model::ALL.iter().map(|m| m.as_str()).collect();
        assert!(message.ends_with(&all.join(", ")), "{message}");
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
    fn default_model_is_claude_opus_5_5() {
        assert_eq!(Model::default().as_str(), "claude-opus-5-5");
    }
}
