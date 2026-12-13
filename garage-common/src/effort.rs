use std::fmt;
use std::str::FromStr;

const DEFAULT_EFFORT: &str = "xhigh";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Effort(String);

impl Effort {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for Effort {
    fn default() -> Self {
        Self(DEFAULT_EFFORT.to_owned())
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Effort {
    type Err = ParseEffortError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().is_empty() {
            Err(ParseEffortError::Blank)
        } else {
            Ok(Self(s.to_owned()))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ParseEffortError {
    #[error("effort must contain a non-whitespace character")]
    Blank,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_any_non_blank_string_unchanged() {
        for effort in [
            "low", "medium", "high", "xhigh", "max", "minimal", "turbo", "Max", " high ",
        ] {
            let parsed: Effort = effort.parse().unwrap();
            assert_eq!(parsed.as_str(), effort);
            assert_eq!(parsed.to_string(), effort);
        }
    }

    #[test]
    fn rejects_blank_strings() {
        for effort in ["", " ", "   ", "\t\n"] {
            assert_eq!(
                effort.parse::<Effort>(),
                Err(ParseEffortError::Blank),
                "{effort:?}"
            );
        }
    }

    #[test]
    fn blank_error_says_what_is_required() {
        assert_eq!(
            ParseEffortError::Blank.to_string(),
            "effort must contain a non-whitespace character"
        );
    }

    #[test]
    fn default_effort_is_xhigh() {
        assert_eq!(Effort::default().as_str(), "xhigh");
    }
}
