use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_IGNORE_PATTERNS: &[&str] = &[
    "target",
    "node_modules",
    ".git",
    ".oxidepm",
    "*.swp",
    "*.swo",
    "*~",
    ".DS_Store",
    "__pycache__",
    "*.pyc",
    "*.pyo",
    "*.log",
    "venv",
    ".venv",
    "dist",
    "build",
    ".next",
    ".cache",
    "coverage",
];

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WatchOptions {
    pub paths: Vec<PathBuf>,
    pub ignore: Vec<String>,
    debounce_ms: u64,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            paths: vec![".".into()],
            ignore: Vec::new(),
            debounce_ms: 200,
        }
    }
}

const REDACTED: &str = "<redacted>";

impl WatchOptions {
    /// Parse watch options from a redacted daemon `status` reply.
    ///
    /// Returns `Ok(None)` when known keys (`paths`, `ignore`, `debounce_ms`) are present as
    /// `"<redacted>"`, so startup discovery does not substitute defaults that discard configured
    /// paths, ignore patterns, or debounce settings. Unknown keys are still rejected as `Err`.
    pub fn from_redacted(redacted: &Value) -> serde_json::Result<Option<Self>> {
        let Some(fields) = redacted.as_object() else {
            return serde_json::from_value(redacted.clone()).map(Some);
        };
        let defaults = serde_json::to_value(Self::default())?;
        let mut check = serde_json::Map::with_capacity(fields.len());
        let mut has_redacted = false;
        for (name, value) in fields {
            if value.as_str() == Some(REDACTED) {
                if let Some(default) = defaults.get(name) {
                    has_redacted = true;
                    check.insert(name.clone(), default.clone());
                } else {
                    check.insert(name.clone(), value.clone());
                }
            } else {
                check.insert(name.clone(), value.clone());
            }
        }
        let parsed: Self = serde_json::from_value(Value::Object(check))?;
        if has_redacted {
            Ok(None)
        } else {
            Ok(Some(parsed))
        }
    }

    pub fn debounce(&self) -> Duration {
        Duration::from_millis(self.debounce_ms.clamp(10, 60_000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_watch_options_are_rejected() {
        let error = serde_json::from_value::<WatchOptions>(serde_json::json!({"debouce_ms": 50}))
            .err()
            .expect("unknown option was accepted");
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn from_redacted_defers_custom_redacted_keys_and_preserves_unknown_field_errors() {
        let defaults = WatchOptions::from_redacted(&serde_json::json!({}))
            .unwrap()
            .expect("empty object should use defaults");
        assert_eq!(defaults.paths, vec![PathBuf::from(".")]);
        assert!(defaults.ignore.is_empty());
        assert_eq!(defaults.debounce(), Duration::from_millis(200));

        for redacted in [
            serde_json::json!({"paths": "<redacted>"}),
            serde_json::json!({"ignore": "<redacted>"}),
            serde_json::json!({"debounce_ms": "<redacted>"}),
            serde_json::json!({
                "paths": "<redacted>",
                "ignore": "<redacted>",
                "debounce_ms": "<redacted>"
            }),
        ] {
            assert!(
                WatchOptions::from_redacted(&redacted).unwrap().is_none(),
                "redacted custom options must not fall back to defaults: {redacted}"
            );
        }

        for unknown in [
            serde_json::json!({"debouce_ms": "<redacted>"}),
            serde_json::json!({"paths": "<redacted>", "debouce_ms": "<redacted>"}),
        ] {
            let err = WatchOptions::from_redacted(&unknown)
                .err()
                .expect("unknown field should fail");
            assert!(err.to_string().contains("unknown field"), "{err}");
        }
    }
}
