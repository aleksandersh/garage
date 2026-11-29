use std::fmt;
use std::str::FromStr;

const DEFAULT_MODEL: &str = "claude-opus-5-5";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Model(String);

impl Model {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for Model {
    fn default() -> Self {
        Self(DEFAULT_MODEL.to_owned())
    }
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Model {
    type Err = ParseModelError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().is_empty() {
            Err(ParseModelError::Blank)
        } else {
            Ok(Self(s.to_owned()))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ParseModelError {
    #[error("model must contain a non-whitespace character")]
    Blank,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_any_non_blank_string_unchanged() {
        for model in [
            "claude-opus-5-5",
            "claude-opus-6-0",
            "opus",
            "CLAUDE-OPUS-4-6",
            "my-custom-model",
            " claude-opus-4-6 ",
            "gpt-4",
        ] {
            let parsed: Model = model.parse().unwrap();
            assert_eq!(parsed.as_str(), model);
            assert_eq!(parsed.to_string(), model);
        }
    }

    #[test]
    fn rejects_blank_strings() {
        for model in ["", " ", "   ", "\t\n"] {
            assert_eq!(
                model.parse::<Model>(),
                Err(ParseModelError::Blank),
                "{model:?}"
            );
        }
    }

    #[test]
    fn blank_error_says_what_is_required() {
        assert_eq!(
            ParseModelError::Blank.to_string(),
            "model must contain a non-whitespace character"
        );
    }

    #[test]
    fn default_model_is_claude_opus_5_5() {
        assert_eq!(Model::default().as_str(), "claude-opus-5-5");
    }
}
