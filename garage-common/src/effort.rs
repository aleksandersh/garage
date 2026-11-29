use std::fmt;
use std::str::FromStr;

use serde_json::Value;

use crate::named_enum::{self, NamedEnum, ParseNamedEnumError};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Effort {
    Low,
    Medium,
    High,
    #[default]
    Xhigh,
    Max,
}

impl NamedEnum for Effort {
    const ALL: &[Self] = &[Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];
    const KIND: &str = "effort";

    fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Effort {
    type Err = ParseNamedEnumError<Self>;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        named_enum::parse_named_enum(s)
    }
}

impl Effort {
    pub fn from_property(value: Value) -> Result<Self, ParseEffortError> {
        match value {
            Value::String(text) => text.parse(),
            other => Err(ParseEffortError::new(other.to_string())),
        }
    }
}

pub type ParseEffortError = ParseNamedEnumError<Effort>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_round_trips_through_strings() {
        for &effort in Effort::ALL {
            assert_eq!(effort.as_str().parse::<Effort>(), Ok(effort));
            assert_eq!(effort.to_string(), effort.as_str());
        }
    }

    #[test]
    fn unknown_effort_lists_allowed_values() {
        let err = "extreme".parse::<Effort>().unwrap_err();
        assert_eq!(err, ParseEffortError::new("extreme".to_owned()));
        assert!(err.to_string().contains("low, medium, high, xhigh, max"));
    }

    #[test]
    fn effort_parsing_is_case_sensitive() {
        assert!("HIGH".parse::<Effort>().is_err());
    }

    #[test]
    fn effort_property_must_be_a_known_string() {
        assert_eq!(Effort::from_property(Value::from("high")), Ok(Effort::High));
        assert_eq!(
            Effort::from_property(Value::from(2)),
            Err(ParseEffortError::new("2".to_owned()))
        );
    }

    #[test]
    fn default_effort_is_xhigh() {
        assert_eq!(Effort::default(), Effort::Xhigh);
    }
}
