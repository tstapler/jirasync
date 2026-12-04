//! Shape check for Atlassian API tokens. Reports facts about the token, never the token.
//! See FINDINGS.md entry 3 for why this exists.

/// A token known to have been cut short by `security add-generic-password -w` (prompt mode).
pub const TRUNCATED_LEN: usize = 128;
pub const EXPECTED_LEN: usize = 192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenShape {
    pub length: usize,
    pub has_prefix: bool,
    /// Ends with `=` followed by 8 hex digits.
    pub has_tail: bool,
    pub has_whitespace: bool,
}

impl TokenShape {
    pub fn of(token: &str) -> Self {
        let tail_ok = token.len() >= 9 && {
            let (head, tail) = token.split_at(token.len() - 8);
            head.ends_with('=') && tail.chars().all(|c| c.is_ascii_hexdigit())
        };
        Self { length: token.chars().count(), has_prefix: token.starts_with("ATATT"), has_tail: tail_ok, has_whitespace: token.chars().any(char::is_whitespace) }
    }

    pub fn looks_valid(&self) -> bool {
        self.length == EXPECTED_LEN && self.has_prefix && self.has_tail && !self.has_whitespace
    }

    pub fn warnings(&self) -> Vec<String> {
        let mut w = vec![];
        if self.length == TRUNCATED_LEN {
            w.push(format!("length is exactly {TRUNCATED_LEN}: the token was likely truncated by `security add-generic-password -w` prompting; re-store it with -w \"$(pbpaste)\""));
        } else if self.length != EXPECTED_LEN {
            w.push(format!("length is {} (expected {EXPECTED_LEN})", self.length));
        }
        if !self.has_prefix {
            w.push("does not start with the expected ATATT prefix".into());
        }
        if !self.has_tail {
            w.push("does not end with '=' plus 8 hex digits".into());
        }
        if self.has_whitespace {
            w.push("contains whitespace".into());
        }
        w
    }

    /// One line safe to print: lengths and booleans only.
    pub fn summary(&self) -> String {
        format!("length={} prefix_ok={} tail_ok={}", self.length, self.has_prefix, self.has_tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> String {
        format!("ATATT{}=1a2b3c4d", "x".repeat(192 - 5 - 9))
    }

    #[test]
    fn shape_should_accept_well_formed_token() {
        let t = good();
        assert_eq!(t.len(), 192);
        let s = TokenShape::of(&t);
        assert!(s.looks_valid(), "{s:?}");
        assert!(s.warnings().is_empty());
    }

    #[test]
    fn shape_should_flag_128_char_token_as_truncated() {
        let s = TokenShape::of(&good()[..128]);
        assert_eq!(s.length, 128);
        assert!(!s.has_tail);
        assert!(s.warnings().iter().any(|w| w.contains("truncated")));
    }

    #[test]
    fn summary_should_not_contain_the_token() {
        let t = good();
        assert!(!TokenShape::of(&t).summary().contains("xxxx"));
    }

    #[test]
    fn shape_should_flag_missing_prefix_and_whitespace() {
        let s = TokenShape::of("abc def=1a2b3c4d");
        assert!(!s.has_prefix && s.has_whitespace && s.has_tail);
    }
}
