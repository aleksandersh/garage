pub fn format_error(err: &(dyn std::error::Error + 'static)) -> String {
    let mut message = err.to_string();
    let mut current: &dyn std::error::Error = err;
    while let Some(source) = current.source() {
        let source_text = source.to_string();
        if !message.contains(&source_text) {
            message.push_str(": ");
            message.push_str(&source_text);
        }
        current = source;
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Inner;

    impl std::fmt::Display for Inner {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("database is locked")
        }
    }

    impl std::error::Error for Inner {}

    #[derive(Debug)]
    struct Outer(Inner);

    impl std::fmt::Display for Outer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "error from database: {}", self.0)
        }
    }

    impl std::error::Error for Outer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn deduplicates_repeated_source_message() {
        let err = Outer(Inner);
        let formatted = format_error(&err);
        assert_eq!(formatted, "error from database: database is locked");
    }

    #[derive(Debug)]
    struct Distinct;

    impl std::fmt::Display for Distinct {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("wrapper message")
        }
    }

    impl std::error::Error for Distinct {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&Inner)
        }
    }

    #[test]
    fn appends_distinct_source() {
        let err = Distinct;
        let formatted = format_error(&err);
        assert_eq!(formatted, "wrapper message: database is locked");
    }

    #[test]
    fn no_source_returns_display() {
        let err = Inner;
        let formatted = format_error(&err);
        assert_eq!(formatted, "database is locked");
    }
}
