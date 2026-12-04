//! The JSON result of one run, including its log path, key lines and parsed report.
//!
//! Output lines are data. Key lines are cut short, stripped of control characters and capped in
//! number, so a program cannot flood the result or smuggle terminal escapes into it.

use std::time::Duration;

use oxidepm_adapter_runs::caps::{CapKind, Ended};
use oxidepm_adapter_unreal::parse::LogReport;
use serde::Serialize;

/// How many key lines a result keeps.
pub const MAX_KEY_LINES: usize = 12;
/// The longest key line kept, in characters.
pub const MAX_KEY_LINE_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunResult {
    pub ok: bool,
    /// `None` when the program was stopped (time limit) or ended by a signal.
    pub exit_code: Option<i32>,
    #[serde(skip)]
    pub signal: Option<i32>,
    pub wall_s: f64,
    #[serde(skip)]
    pub elapsed: Duration,
    /// The log of the run (everything the program printed).
    pub log: String,
    #[serde(skip)]
    pub log_complete: bool,
    #[serde(skip)]
    pub log_sha256: Option<String>,
    pub key_lines: Vec<String>,
    pub parsed: LogReport,
    /// `major.minor.patch` as the engine's own version file says, or the version the packaged
    /// game printed; `null` when it is not known.
    pub engine_version: Option<String>,
    pub kind: String,
    pub timed_out: bool,
    #[serde(skip)]
    pub stopped: bool,
    pub dry_run: bool,
    /// The program and its arguments, as started.
    pub argv: Vec<String>,
    pub warnings: Vec<String>,
}

impl RunResult {
    pub fn ended(&self) -> Option<Ended> {
        if self.timed_out {
            Some(Ended::Capped(CapKind::Wall))
        } else if self.stopped {
            Some(Ended::Aborted)
        } else {
            self.exit_code
                .map(Ended::Exited)
                .or_else(|| self.signal.map(Ended::Signaled))
        }
    }
}

fn clean(line: &str) -> String {
    let spaced: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = spaced.trim();
    if trimmed.chars().count() > MAX_KEY_LINE_CHARS {
        let mut cut: String = trimmed.chars().take(MAX_KEY_LINE_CHARS).collect();
        cut.push_str("...");
        return cut;
    }
    trimmed.to_string()
}

/// Is this line one worth keeping in the result?
fn is_key(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error")
        || lower.contains("conflicting instance")
        || lower.starts_with("result:")
        || lower.contains("exitcode=")
        || lower.contains("fixture_marker")
        || lower.contains("build successful")
        || lower.contains("failure -")
        || lower.contains("success -")
}

/// Collects key lines and the engine version from a stream of output lines.
#[derive(Debug, Default)]
pub struct Scan {
    pub key_lines: Vec<String>,
    pub engine_version: Option<String>,
}

impl Scan {
    pub fn line(&mut self, line: &str) {
        if self.engine_version.is_none() {
            const KEY: &str = "enginereleaseversion=\"";
            if let Some(at) = line.find(KEY) {
                let rest = &line[at + KEY.len()..];
                if let Some(end) = rest.find('"') {
                    let version = &rest[..end];
                    if crate::flags::major_minor(version).is_some() {
                        self.engine_version = Some(version.to_string());
                    }
                }
            }
        }
        if self.key_lines.len() < MAX_KEY_LINES && is_key(line) {
            let line = clean(line);
            if !line.is_empty() {
                self.key_lines.push(line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_lines_are_kept_short_and_without_control_characters() {
        let mut scan = Scan::default();
        scan.line("ordinary line");
        scan.line("LogCook: Error: bad \u{1b}[31mred\u{1b}[0m asset");
        scan.line(&format!("Error: {}", "x".repeat(500)));
        assert_eq!(scan.key_lines.len(), 2);
        assert!(!scan.key_lines[0].contains('\u{1b}'));
        assert!(scan.key_lines[1].chars().count() <= MAX_KEY_LINE_CHARS + 3);
        assert!(scan.key_lines[1].ends_with("..."));
    }

    #[test]
    fn the_number_of_key_lines_is_capped() {
        let mut scan = Scan::default();
        for i in 0..100 {
            scan.line(&format!("error {i}"));
        }
        assert_eq!(scan.key_lines.len(), MAX_KEY_LINES);
    }

    #[test]
    fn the_engine_version_comes_from_the_metadata_line_once() {
        let mut scan = Scan::default();
        scan.line("LogCsvProfiler: Display: Metadata set : enginereleaseversion=\"5.5.0\"");
        scan.line("LogCsvProfiler: Display: Metadata set : enginereleaseversion=\"9.9.9\"");
        assert_eq!(scan.engine_version.as_deref(), Some("5.5.0"));
        let mut other = Scan::default();
        other.line("enginereleaseversion=\"<script>\"");
        assert_eq!(other.engine_version, None);
    }

    #[test]
    fn a_result_serialises_with_the_documented_fields() {
        let result = RunResult {
            ok: true,
            exit_code: Some(0),
            signal: None,
            wall_s: 1.5,
            elapsed: Duration::from_millis(1500),
            log: "/w/logs/a.log".into(),
            log_complete: true,
            log_sha256: None,
            key_lines: vec!["Result: Succeeded".into()],
            parsed: LogReport::default(),
            engine_version: Some("5.5.0".into()),
            kind: "ubt".into(),
            timed_out: false,
            stopped: false,
            dry_run: false,
            argv: vec!["Build.sh".into()],
            warnings: vec![],
        };
        let value = serde_json::to_value(&result).unwrap();
        for key in [
            "ok",
            "exit_code",
            "wall_s",
            "log",
            "key_lines",
            "parsed",
            "engine_version",
        ] {
            assert!(value.get(key).is_some(), "{key}");
        }
    }
}
