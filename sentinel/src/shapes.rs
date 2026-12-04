//! Secret-shaped text recognized by Sentinel.

pub struct Shape {
    pub id: &'static str,
    pub pattern: &'static str,
    pub critical: bool,
}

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
