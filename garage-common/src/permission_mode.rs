use std::fmt;
use std::str::FromStr;

const DEFAULT_PERMISSION_MODE: &str = "auto";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PermissionMode(String);

impl PermissionMode {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for PermissionMode {
    fn default() -> Self {
        Self(DEFAULT_PERMISSION_MODE.to_owned())
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for PermissionMode {
    type Err = ParsePermissionModeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().is_empty() {
            Err(ParsePermissionModeError::Blank)
        } else {
            Ok(Self(s.to_owned()))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ParsePermissionModeError {
    #[error("permission_mode must contain a non-whitespace character")]
    Blank,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_any_non_blank_string_unchanged() {
        for mode in [
            "auto",
            "acceptEdits",
            "plan",
            "bypassPermissions",
            "someFutureMode",
            "ACCEPTEDITS",
            " plan ",
        ] {
            let parsed: PermissionMode = mode.parse().unwrap();
            assert_eq!(parsed.as_str(), mode);
            assert_eq!(parsed.to_string(), mode);
        }
    }

    #[test]
    fn rejects_blank_strings() {
        for mode in ["", " ", "   ", "\t\n"] {
            assert_eq!(
                mode.parse::<PermissionMode>(),
                Err(ParsePermissionModeError::Blank),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn blank_error_says_what_is_required() {
        assert_eq!(
            ParsePermissionModeError::Blank.to_string(),
            "permission_mode must contain a non-whitespace character"
        );
    }

    #[test]
    fn default_permission_mode_is_auto() {
        assert_eq!(PermissionMode::default().as_str(), "auto");
    }
}
