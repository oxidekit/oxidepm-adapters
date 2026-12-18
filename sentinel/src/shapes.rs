//! Secret-shaped text recognized by Sentinel.

use std::sync::LazyLock;

use regex::RegexSet;

pub struct Shape {
    pub id: &'static str,
    pub pattern: &'static str,
    pub critical: bool,
}

pub const CANARY_PATTERN: &str = r"oxd_canary_[0-9a-f]{32}";

pub const SECRET_SHAPES: &[Shape] = &[
    Shape {
        id: "private_key",
        pattern: r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
        critical: true,
    },
    Shape {
        id: "github_token",
        pattern: r"\bgh[pousr]_[A-Za-z0-9]{36,}\b",
        critical: false,
    },
    Shape {
        id: "aws_access_key",
        pattern: r"\bAKIA[0-9A-Z]{16}\b",
        critical: false,
    },
    Shape {
        id: "slack_token",
        pattern: r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b",
        critical: false,
    },
    Shape {
        id: "api_token",
        pattern: r"\bsk-[A-Za-z0-9]{20,}\b",
        critical: false,
    },
];

static SENSITIVE_SET: LazyLock<RegexSet> = LazyLock::new(|| {
    let mut patterns: Vec<&str> = SECRET_SHAPES.iter().map(|shape| shape.pattern).collect();
    patterns.push(CANARY_PATTERN);
    patterns.push(r"\bsk-[A-Za-z0-9_-]{20,}\b");
    RegexSet::new(patterns).expect("valid secret shape patterns")
});

/// True when text matches any built-in secret shape or Sentinel canary pattern.
pub fn contains_secret_or_canary(text: &str) -> bool {
    SENSITIVE_SET.is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_secret_shapes_and_canaries_without_flagging_plain_tokens() {
        for sensitive in [
            "AKIAIOSFODNN7EXAMPLE",
            "app:AKIAIOSFODNN7EXAMPLE",
            "ghp_0123456789abcdefghijklmnopqrstuvwxyz",
            "xoxb-1234567890-abcdef",
            "sk-0123456789abcdefghij",
            "sk-ant-api03-0123456789abcdefghij",
            "oxd_canary_0123456789abcdef0123456789abcdef",
            "-----BEGIN PRIVATE KEY-----",
        ] {
            assert!(contains_secret_or_canary(sensitive), "{sensitive}");
        }
        for safe in [
            "disk:1",
            "crash_loop",
            "h-0123456789abcdef",
            "b-0123456789abcdef",
            "disk-0123456789abcdefghij",
            "oxd_canary_short",
        ] {
            assert!(!contains_secret_or_canary(safe), "{safe}");
        }
    }
}
