use std::fmt;
use std::str::FromStr;

const DEFAULT_SANDBOX: &str = "workspace-write";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Sandbox(String);

impl Sandbox {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for Sandbox {
    fn default() -> Self {
        Self(DEFAULT_SANDBOX.to_owned())
    }
}

impl fmt::Display for Sandbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Sandbox {
    type Err = ParseSandboxError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().is_empty() {
            Err(ParseSandboxError::Blank)
        } else {
            Ok(Self(s.to_owned()))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ParseSandboxError {
    #[error("sandbox must contain a non-whitespace character")]
    Blank,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_any_non_blank_string_unchanged() {
        for sandbox in [
            "read-only",
            "workspace-write",
            "danger-full-access",
            "some-future-mode",
            " READ-ONLY ",
        ] {
            let parsed: Sandbox = sandbox.parse().unwrap();
            assert_eq!(parsed.as_str(), sandbox);
            assert_eq!(parsed.to_string(), sandbox);
        }
    }

    #[test]
    fn rejects_blank_strings() {
        for sandbox in ["", " ", "\t\n"] {
            assert_eq!(
                sandbox.parse::<Sandbox>(),
                Err(ParseSandboxError::Blank),
                "{sandbox:?}"
            );
        }
        assert_eq!(
            ParseSandboxError::Blank.to_string(),
            "sandbox must contain a non-whitespace character"
        );
    }

    #[test]
    fn default_sandbox_is_workspace_write() {
        assert_eq!(Sandbox::default().as_str(), "workspace-write");
    }
}
