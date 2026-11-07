use std::fmt;
use std::str::FromStr;

const MAX_LENGTH: usize = 64;
const SEGMENT_SEPARATOR: char = '/';
const RESERVED_SEGMENT: &str = ".git";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorktreeName(String);

impl WorktreeName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorktreeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for WorktreeName {
    type Err = ParseWorktreeNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        check(s)
            .map(|()| WorktreeName(s.to_owned()))
            .map_err(|rule| ParseWorktreeNameError {
                name: s.to_owned(),
                rule,
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorktreeNameRule {
    NonEmpty,
    MaxLength,
    NoLeadingDash,
    NoDotSegments,
    NoGitSegment,
    SegmentCharacters,
    NoDoubleDot,
    NoTrailingDotOrLock,
}

impl fmt::Display for WorktreeNameRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorktreeNameRule::NonEmpty => f.write_str("must not be empty"),
            WorktreeNameRule::MaxLength => write!(f, "must be {MAX_LENGTH} characters or fewer"),
            WorktreeNameRule::NoLeadingDash => f.write_str("must not start with '-'"),
            WorktreeNameRule::NoDotSegments => f.write_str("must not contain '.' or '..' segments"),
            WorktreeNameRule::NoGitSegment => {
                write!(f, "must not contain a '{RESERVED_SEGMENT}' segment")
            }
            WorktreeNameRule::SegmentCharacters => f.write_str(
                "each '/'-separated segment must be non-empty and contain only letters, digits, \
                 dots, underscores and dashes",
            ),
            WorktreeNameRule::NoDoubleDot => f.write_str("must not contain '..'"),
            WorktreeNameRule::NoTrailingDotOrLock => {
                f.write_str("must not end with '.' or '.lock'")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid worktree name '{name}': {rule}")]
pub struct ParseWorktreeNameError {
    pub name: String,
    pub rule: WorktreeNameRule,
}

fn check(name: &str) -> Result<(), WorktreeNameRule> {
    if name.is_empty() {
        return Err(WorktreeNameRule::NonEmpty);
    }
    if name.chars().count() > MAX_LENGTH {
        return Err(WorktreeNameRule::MaxLength);
    }
    if name.starts_with('-') {
        return Err(WorktreeNameRule::NoLeadingDash);
    }
    name.split(SEGMENT_SEPARATOR).try_for_each(check_segment)?;
    if name.contains("..") {
        return Err(WorktreeNameRule::NoDoubleDot);
    }
    if name.ends_with('.') || name.strip_suffix("lock").is_some_and(|s| s.ends_with('.')) {
        return Err(WorktreeNameRule::NoTrailingDotOrLock);
    }
    Ok(())
}

fn check_segment(segment: &str) -> Result<(), WorktreeNameRule> {
    if segment == "." || segment == ".." {
        return Err(WorktreeNameRule::NoDotSegments);
    }
    if segment.to_ascii_lowercase().trim_end_matches('.') == RESERVED_SEGMENT {
        return Err(WorktreeNameRule::NoGitSegment);
    }
    if segment.is_empty() || !segment.chars().all(is_segment_character) {
        return Err(WorktreeNameRule::SegmentCharacters);
    }
    Ok(())
}

fn is_segment_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn broken_rule(name: &str) -> WorktreeNameRule {
        name.parse::<WorktreeName>().unwrap_err().rule
    }

    #[test]
    fn valid_names_round_trip_through_strings() {
        let longest = "x".repeat(MAX_LENGTH);
        for name in [
            "feat-x",
            "feature/login",
            "v1.2_fix",
            "a.b/c-d",
            "feat/-x",
            ".github/ci",
            "x.gitignore",
            longest.as_str(),
        ] {
            let parsed = name.parse::<WorktreeName>().unwrap();

            assert_eq!(parsed.as_str(), name);
            assert_eq!(parsed.to_string(), name);
        }
    }

    #[test]
    fn invalid_names_name_the_broken_rule() {
        let too_long = "x".repeat(MAX_LENGTH + 1);
        let non_ascii = "ф".repeat(MAX_LENGTH);
        let cases = [
            ("", WorktreeNameRule::NonEmpty),
            (too_long.as_str(), WorktreeNameRule::MaxLength),
            ("-x", WorktreeNameRule::NoLeadingDash),
            ("--help", WorktreeNameRule::NoLeadingDash),
            (".", WorktreeNameRule::NoDotSegments),
            ("..", WorktreeNameRule::NoDotSegments),
            ("a/../b", WorktreeNameRule::NoDotSegments),
            ("a/./b", WorktreeNameRule::NoDotSegments),
            (".git", WorktreeNameRule::NoGitSegment),
            ("a/.GIT", WorktreeNameRule::NoGitSegment),
            (".git../a", WorktreeNameRule::NoGitSegment),
            ("a//b", WorktreeNameRule::SegmentCharacters),
            ("/a", WorktreeNameRule::SegmentCharacters),
            ("a/", WorktreeNameRule::SegmentCharacters),
            ("feat x", WorktreeNameRule::SegmentCharacters),
            ("feat~1", WorktreeNameRule::SegmentCharacters),
            ("a\\b", WorktreeNameRule::SegmentCharacters),
            (non_ascii.as_str(), WorktreeNameRule::SegmentCharacters),
            ("a..b", WorktreeNameRule::NoDoubleDot),
            ("a.", WorktreeNameRule::NoTrailingDotOrLock),
            ("a/b.lock", WorktreeNameRule::NoTrailingDotOrLock),
        ];

        for (name, rule) in cases {
            assert_eq!(broken_rule(name), rule, "{name}");
        }
    }

    #[test]
    fn error_names_the_worktree_and_the_broken_rule() {
        let err = "-x".parse::<WorktreeName>().unwrap_err();

        assert_eq!(
            err,
            ParseWorktreeNameError {
                name: "-x".to_owned(),
                rule: WorktreeNameRule::NoLeadingDash,
            }
        );
        assert_eq!(
            err.to_string(),
            "invalid worktree name '-x': must not start with '-'"
        );
        assert_eq!(
            "x".repeat(MAX_LENGTH + 1)
                .parse::<WorktreeName>()
                .unwrap_err()
                .rule
                .to_string(),
            "must be 64 characters or fewer"
        );
    }
}
