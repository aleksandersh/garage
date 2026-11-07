use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Effort {
    Low,
    Medium,
    High,
    #[default]
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 5] = [
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Effort {
    type Err = ParseEffortError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Effort::ALL
            .into_iter()
            .find(|effort| effort.as_str() == s)
            .ok_or_else(|| ParseEffortError(s.to_owned()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseEffortError(pub String);

impl fmt::Display for ParseEffortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let allowed: Vec<&str> = Effort::ALL.iter().map(|e| e.as_str()).collect();
        write!(
            f,
            "invalid effort '{}': expected one of {}",
            self.0,
            allowed.join(", ")
        )
    }
}

impl std::error::Error for ParseEffortError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_round_trips_through_strings() {
        for effort in Effort::ALL {
            assert_eq!(effort.as_str().parse::<Effort>(), Ok(effort));
            assert_eq!(effort.to_string(), effort.as_str());
        }
    }

    #[test]
    fn unknown_effort_lists_allowed_values() {
        let err = "extreme".parse::<Effort>().unwrap_err();
        assert_eq!(err, ParseEffortError("extreme".to_owned()));
        assert!(err.to_string().contains("low, medium, high, xhigh, max"));
    }

    #[test]
    fn effort_parsing_is_case_sensitive() {
        assert!("HIGH".parse::<Effort>().is_err());
    }

    #[test]
    fn default_effort_is_xhigh() {
        assert_eq!(Effort::default(), Effort::Xhigh);
    }
}
