//! Extract structured fields from Unreal build and runtime logs.

use std::borrow::Cow;
use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_PARSED_LINES: usize = 200_000;
const MAX_DETAIL_CHARS: usize = 200;
const MAX_CONTEXT_LINES: usize = 2;
const MAX_MARKERS: usize = 20;
const MAX_MARKER_CHARS: usize = 120;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultCode {
    Succeeded,
    Failed,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Build,
    Cook,
    Stage,
    Archive,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShaderStage {
    #[default]
    None,
    Compiling,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorContext {
    pub line: String,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogReport {
    pub result_code: ResultCode,
    pub result_reason: Option<String>,
    pub exit_code: Option<i32>,
    pub cook_time_s: Option<f64>,
    pub build_time_s: Option<f64>,
    pub errors: usize,
    pub warnings: usize,
    pub first_error: Option<ErrorContext>,
    pub conflicting_instance: bool,
    pub mutex_hash: Option<String>,
    pub stage: Option<Stage>,
    pub stage_complete: Option<bool>,
    pub shader_stage: ShaderStage,
    pub shaders_compiled: Option<u64>,
    pub markers: Vec<String>,
    pub truncated: bool,
    pub lines: usize,
    pub lines_skipped: usize,
}

#[derive(Debug, Default)]
pub struct Parser {
    report: LogReport,
    previous: VecDeque<String>,
    summary_counts: Option<(usize, usize)>,
    commandlet_time_s: Option<f64>,
    result_since_stage_start: bool,
}

impl Parser {
    /// Read one physical line of UTF-8 text.
    pub fn line(&mut self, line: &str) {
        self.line_bytes(line.as_bytes());
    }

    /// Read one physical line from a byte stream, decoding only its bounded prefix.
    pub fn line_bytes(&mut self, line: &[u8]) {
        self.report.lines += 1;
        if self.report.lines > MAX_PARSED_LINES {
            self.report.lines_skipped += 1;
            return;
        }
        let line = String::from_utf8_lossy(&line[..line.len().min(MAX_LINE_BYTES)]);
        let line = without_ansi(&line);
        self.parse_line(&line);
    }

    fn parse_line(&mut self, line: &str) {
        let trimmed = line.trim();
        let log = unreal_message(trimmed);
        let message = log.unwrap_or(trimmed);
        let message = message.strip_prefix("Display:").map_or(message, str::trim);

        if let Some((result, reason)) = ubt_result(message) {
            self.record_result(result, reason);
        }
        if let Some((code, reason)) = uat_exit(message) {
            self.report.exit_code = Some(code);
            let result = if code == 0 {
                ResultCode::Succeeded
            } else {
                ResultCode::Failed
            };
            self.record_result(result, reason);
        }
        if let Some((result, errors, warnings)) = commandlet_summary(message) {
            self.summary_counts = Some((errors, warnings));
            self.record_result(result, None);
        }

        if let Some(time) = seconds(message, "Cook command time:") {
            self.report.cook_time_s = Some(time);
        }
        if let Some(time) = seconds(message, "Total execution time:")
            .or_else(|| seconds(message, "BuildCookRun time:"))
        {
            self.report.build_time_s = Some(time);
        }
        if let Some(time) = seconds(message, "Execution of commandlet took:") {
            self.commandlet_time_s = Some(time);
        }

        if let Some(stage) = stage_line(message, "STARTED") {
            self.report.stage = Some(stage);
            self.report.stage_complete = Some(false);
            self.result_since_stage_start = false;
        }
        if let Some(stage) = stage_line(message, "COMPLETED") {
            if self.report.stage == Some(stage) {
                self.report.stage_complete = Some(true);
            }
        }

        if trimmed.starts_with("A conflicting instance of ") {
            self.report.conflicting_instance = true;
            if let Some(hash) = mutex_hash(trimmed) {
                self.report.mutex_hash = Some(hash.to_string());
            }
        }
        self.read_shader_line(message);

        if self.report.markers.len() < MAX_MARKERS {
            if let Some((_, text)) = trimmed.split_once("FIXTURE_MARKER:") {
                self.report.markers.push(clean(text, MAX_MARKER_CHARS));
            }
        }

        let is_error = message.starts_with("ERROR:")
            || log.is_some_and(|text| text.starts_with("Error:"))
            || [" error:", " error C", ": error "]
                .iter()
                .any(|pattern| trimmed.contains(pattern));
        let is_warning = message.starts_with("WARNING:")
            || log.is_some_and(|text| text.starts_with("Warning:"))
            || [" warning:", " warning C", ": warning "]
                .iter()
                .any(|pattern| trimmed.contains(pattern));
        self.report.errors += usize::from(is_error);
        self.report.warnings += usize::from(is_warning);
        self.keep_context(line, is_error);
    }

    fn record_result(&mut self, result: ResultCode, reason: Option<&str>) {
        self.report.result_code = result;
        self.report.result_reason = reason.map(|text| clean(text, MAX_DETAIL_CHARS));
        self.report.conflicting_instance |= reason == Some("ConflictingInstance");
        self.result_since_stage_start = true;
    }

    fn read_shader_line(&mut self, message: &str) {
        if let Some((workers, _)) = message
            .strip_prefix("Using ")
            .and_then(|text| text.split_once(" local workers"))
        {
            if workers.parse::<u64>().is_ok() {
                self.report.shader_stage = ShaderStage::Compiling;
            }
        }
        if let Some(count) = message
            .strip_prefix("Shaders Compiled:")
            .and_then(|text| text.trim().parse().ok())
        {
            self.report.shaders_compiled = Some(count);
        }
        if message.starts_with("Exiting ShaderCompilingThread") {
            self.report.shader_stage = ShaderStage::Done;
        }
    }

    fn keep_context(&mut self, line: &str, is_error: bool) {
        if let Some(context) = &mut self.report.first_error {
            if context.after.len() < MAX_CONTEXT_LINES {
                context.after.push(clean(line, MAX_DETAIL_CHARS));
            }
        } else if is_error {
            self.report.first_error = Some(ErrorContext {
                line: clean(line, MAX_DETAIL_CHARS),
                before: self.previous.drain(..).collect(),
                after: Vec::new(),
            });
        } else {
            if self.previous.len() == MAX_CONTEXT_LINES {
                self.previous.pop_front();
            }
            self.previous.push_back(clean(line, MAX_DETAIL_CHARS));
        }
    }

    pub fn finish(mut self) -> LogReport {
        if let Some((errors, warnings)) = self.summary_counts {
            self.report.errors = errors;
            self.report.warnings = warnings;
        }
        self.report.cook_time_s = self.report.cook_time_s.or(self.commandlet_time_s);
        self.report.truncated = self.report.lines != 0
            && (self.report.result_code == ResultCode::Unknown
                || (self.report.stage_complete == Some(false) && !self.result_since_stage_start));
        self.report
    }
}

pub fn parse_text(text: &str) -> LogReport {
    let mut parser = Parser::default();
    for line in text.lines() {
        parser.line(line);
    }
    parser.finish()
}

pub fn parse_bytes(bytes: &[u8]) -> LogReport {
    let mut parser = Parser::default();
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        parser.line_bytes(line.strip_suffix(b"\r").unwrap_or(line));
    }
    parser.finish()
}

fn clean(text: &str, max_chars: usize) -> String {
    let mut text: String = text
        .chars()
        .filter(|c| !c.is_control())
        .skip_while(|c| c.is_whitespace())
        .take(max_chars)
        .collect();
    text.truncate(text.trim_end().len());
    text
}

fn without_ansi(line: &str) -> Cow<'_, str> {
    if !line.contains(['\x1b', '\u{009b}', '\u{009d}']) {
        return Cow::Borrowed(line);
    }
    let mut clean = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        let escape = match c {
            '\x1b' => chars.next(),
            '\u{009b}' => Some('['),
            '\u{009d}' => Some(']'),
            _ => {
                clean.push(c);
                continue;
            }
        };
        match escape {
            Some('[') => {
                chars.by_ref().find(|c| ('\x40'..='\x7e').contains(c));
            }
            Some(']' | 'P' | 'X' | '^' | '_') => {
                let mut escaped = false;
                for c in chars.by_ref() {
                    if c == '\x07' || c == '\u{009c}' || (escaped && c == '\\') {
                        break;
                    }
                    escaped = c == '\x1b';
                }
            }
            Some('\x20'..='\x2f') => {
                chars.by_ref().find(|c| !('\x20'..='\x2f').contains(c));
            }
            _ => {}
        }
    }
    Cow::Owned(clean)
}

fn unreal_message(mut text: &str) -> Option<&str> {
    while let Some(prefix) = text.strip_prefix('[') {
        text = prefix.split_once(']')?.1.trim_start();
    }
    let (category, message) = text.strip_prefix("Log")?.split_once(':')?;
    (!category.is_empty()
        && category
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    .then(|| message.trim_start())
}

fn parenthesized(text: &str) -> Option<&str> {
    let reason = text.trim().strip_prefix('(')?.strip_suffix(')')?.trim();
    (!reason.is_empty()).then_some(reason)
}

fn ubt_result(text: &str) -> Option<(ResultCode, Option<&str>)> {
    let status = text.strip_prefix("Result:")?.trim_start();
    let (word, rest) = result_token(status);
    match word {
        "Succeeded" => Some((ResultCode::Succeeded, None)),
        "Failed" => Some((ResultCode::Failed, parenthesized(rest))),
        _ => None,
    }
}

fn uat_exit(text: &str) -> Option<(i32, Option<&str>)> {
    let exit = text.strip_prefix("AutomationTool exiting with ExitCode=")?;
    let (code, rest) = result_token(exit);
    Some((code.parse().ok()?, parenthesized(rest)))
}

fn result_token(text: &str) -> (&str, &str) {
    let end = text
        .find(|c: char| c.is_ascii_whitespace() || c == '(')
        .unwrap_or(text.len());
    text.split_at(end)
}

fn commandlet_summary(text: &str) -> Option<(ResultCode, usize, usize)> {
    let (status, counts) = text.split_once(" - ")?;
    let status = match status {
        "Success" => ResultCode::Succeeded,
        "Failure" => ResultCode::Failed,
        _ => return None,
    };
    let (errors, warnings) = counts.split_once(" error(s), ")?;
    let warnings = warnings.strip_suffix(" warning(s)")?;
    Some((status, errors.parse().ok()?, warnings.parse().ok()?))
}

fn seconds(text: &str, prefix: &str) -> Option<f64> {
    let value: f64 = text
        .strip_prefix(prefix)?
        .split_ascii_whitespace()
        .next()?
        .parse()
        .ok()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn stage_line(text: &str, status: &str) -> Option<Stage> {
    let banner = text
        .strip_prefix("********** ")?
        .strip_suffix(" **********")?;
    let (name, event) = banner.split_once(" COMMAND ")?;
    if event != status {
        return None;
    }
    match name {
        "BUILD" => Some(Stage::Build),
        "COOK" => Some(Stage::Cook),
        "STAGE" => Some(Stage::Stage),
        "ARCHIVE" => Some(Stage::Archive),
        _ => None,
    }
}

fn mutex_hash(text: &str) -> Option<&str> {
    let (_, hash) = text
        .strip_suffix(" is already running.")?
        .rsplit_once("UnrealBuildTool_Mutex_")?;
    ((8..=64).contains(&hash.len()) && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_result_wins_and_replaces_its_reason() {
        let mut parser = Parser::default();
        parser.line("Result: Succeeded");
        parser.line("Result: Failed (OtherCompilationError)");
        parser.line("Result: gibberish");
        let report = parser.finish();
        assert_eq!(report.result_code, ResultCode::Failed);
        assert_eq!(
            report.result_reason.as_deref(),
            Some("OtherCompilationError")
        );
        let report = parse_text(
            "Result: Failed (OtherCompilationError)\nAutomationTool exiting with ExitCode=0\n",
        );
        assert_eq!(report.result_code, ResultCode::Succeeded);
        assert_eq!(report.result_reason, None);
        assert_eq!(report.exit_code, Some(0));
    }

    #[test]
    fn diagnostics_use_the_summary_when_available() {
        let lines = concat!(
            "foo.cpp: error: missing header\n",
            "foo.cpp: error C1234: missing declaration\n",
            "tool: error bad option\n",
            "LogCook: Error: failed load\n",
            "ERROR: cook failed\n",
            "foo.cpp: warning: unused include\n",
            "foo.cpp: warning C1234: unused declaration\n",
            "tool: warning deprecated option\n",
            "LogCook: Warning: fallback\n",
            "WARNING: a warning\n",
            "LogInit: Display: Success - 2 error(s), 3 warning(s)\n",
            "LogInit: Display: Failure - 6 error(s), 7 warning(s)\n",
        );
        let report = parse_text(lines);
        assert_eq!((report.errors, report.warnings), (6, 7));
        assert_eq!(report.result_code, ResultCode::Failed);
        let (diagnostics, _) = lines.split_once("LogInit:").unwrap();
        let report = parse_text(diagnostics);
        assert_eq!((report.errors, report.warnings), (5, 5));
        let first = report.first_error.unwrap();
        assert_eq!(first.line, "foo.cpp: error: missing header");
        assert!(first.before.is_empty());
        assert_eq!(first.after.len(), 2);
    }

    #[test]
    fn timings_are_finite_and_cook_timing_takes_precedence() {
        let report = parse_text(concat!(
            "Cook command time: 14.2 s\n",
            "Execution of commandlet took: 12.4 seconds, PeakPhysMemoryMB=128 MB\n",
            "BuildCookRun time: 18.45 s\n",
            "Cook command time: NaN s\n",
            "BuildCookRun time: -1 s\n",
            "Total execution time: inf seconds\n",
        ));
        assert_eq!(report.cook_time_s, Some(14.2));
        assert_eq!(report.build_time_s, Some(18.45));
    }

    #[test]
    fn stage_completion_matches_the_latest_start() {
        let report = parse_text(concat!(
            "********** BUILD COMMAND STARTED **********\n",
            "Result: Succeeded\n",
            "********** BUILD COMMAND COMPLETED **********\n",
            "********** COOK COMMAND STARTED **********\n",
            "********** BUILD COMMAND COMPLETED **********\n",
        ));
        assert_eq!(report.stage, Some(Stage::Cook));
        assert_eq!(report.stage_complete, Some(false));
        assert!(report.truncated);
        let report = parse_text("********** ARCHIVE COMMAND COMPLETED **********\n");
        assert_eq!(report.stage, None);
        assert!(report.truncated);
        let report = parse_text(concat!(
            "********** STAGE COMMAND STARTED **********\n",
            "********** STAGE COMMAND COMPLETED **********\n",
        ));
        assert_eq!(report.stage, Some(Stage::Stage));
        assert_eq!(report.stage_complete, Some(true));
        assert!(report.truncated);
    }

    #[test]
    fn only_complete_hexadecimal_mutex_hashes_are_kept() {
        for hash in ["abcdef0", "1234567g", "12345678zzz", &"a".repeat(65)] {
            let report = parse_text(&format!(
                "A conflicting instance of Global\\UnrealBuildTool_Mutex_{hash} is already running."
            ));
            assert!(report.conflicting_instance);
            assert_eq!(report.mutex_hash, None, "{hash}");
        }
        for hash in ["123456AB", &"a".repeat(64)] {
            let report = parse_text(&format!(
                "A conflicting instance of Global\\UnrealBuildTool_Mutex_{hash} is already running."
            ));
            assert_eq!(report.mutex_hash.as_deref(), Some(hash));
        }
        assert!(parse_text("Result: Failed (ConflictingInstance)").conflicting_instance);
    }

    #[test]
    fn retained_text_is_clean_and_bounded_in_characters() {
        let long = "🦀".repeat(300);
        let mut parser = Parser::default();
        parser.line("this line is outside the error context");
        parser.line(&format!("\u{1b}[34m{long}\u{1b}[0m"));
        parser.line(&format!("\u{1b}]0;title\u{7}{long}\u{0}"));
        parser.line(&format!("\u{1b}[31mERROR:\u{1b}[0m \t{long}"));
        parser.line(&format!("{long}\u{7}"));
        parser.line(&long);
        parser.line("this line is outside the error context");
        for _ in 0..21 {
            parser.line(&format!("FIXTURE_MARKER: \u{1b}[32m{long}\u{1b}[0m\u{7}"));
        }
        parser.line(&format!("Result: Failed (\u{1b}[31m{long}\u{1b}[0m)"));
        let report = parser.finish();
        let context = report.first_error.unwrap();
        assert_eq!((context.before.len(), context.after.len()), (2, 2));
        assert!(context.line.starts_with("ERROR:"));
        for line in context.before.iter().chain(&context.after) {
            assert_eq!(line, &"🦀".repeat(200));
        }
        assert_eq!(context.line.chars().count(), 200);
        assert!(!context.line.chars().any(char::is_control));
        assert_eq!(report.result_reason, Some("🦀".repeat(200)));
        assert_eq!(report.markers, vec!["🦀".repeat(120); 20]);
    }

    #[test]
    fn only_the_first_part_of_an_oversized_line_is_parsed() {
        let mut text = "FIXTURE_MARKER: prefix".to_string();
        text.push_str(&" ".repeat(64 * 1024));
        text.push_str("suffix\n");
        text.push_str(&"x".repeat(64 * 1024));
        text.push_str(" error: outside the line limit\nResult: Succeeded\n");
        let report = parse_bytes(text.as_bytes());
        assert_eq!(report.markers, ["prefix"]);
        assert_eq!(report.errors, 0);
        assert_eq!(report.result_code, ResultCode::Succeeded);
        assert_eq!((report.lines, report.lines_skipped), (3, 0));
    }

    #[test]
    fn malformed_input_is_counted_without_exceeding_the_report_limits() {
        let mut state = 42u32;
        let soup = (0..1024 * 1024)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect::<Vec<_>>();
        let soup_lines = soup.split_inclusive(|&b| b == b'\n').count();
        let cases = [
            ("empty", vec![], 0, 0),
            ("newlines", b"\n\n\n".to_vec(), 3, 0),
            ("long line", vec![b'x'; 5 * 1024 * 1024], 1, 0),
            ("NUL", vec![0; 4], 1, 0),
            ("invalid UTF-8", b"ERROR: \xff\xfe".to_vec(), 1, 0),
            ("ANSI", b"\x1b[31mERROR: bad\x1b[0m".to_vec(), 1, 0),
            ("line count", b"x\n".repeat(300_000), 300_000, 100_000),
            ("repeated prefix", b"Result: ".repeat(150_000), 1, 0),
            ("byte soup", soup, soup_lines, 0),
        ];
        for (name, bytes, lines, skipped) in cases {
            let report = parse_bytes(&bytes);
            assert_eq!(
                (report.lines, report.lines_skipped),
                (lines, skipped),
                "{name}"
            );
            assert_eq!(report.truncated, lines != 0, "{name}");
            assert!(
                serde_json::to_vec(&report).unwrap().len() < 16_384,
                "{name}"
            );
        }
        let report = parse_bytes(b"ERROR: \xff\xfe");
        assert_eq!(report.first_error.unwrap().line, "ERROR: \u{fffd}\u{fffd}");
    }

    #[test]
    fn structured_fields_stop_at_the_line_count_limit() {
        let mut text = "ordinary line\n".repeat(199_999);
        text.push_str("FIXTURE_MARKER: kept\nERROR: ignored\nResult: Succeeded\n");
        let report = parse_text(&text);
        assert_eq!((report.lines, report.lines_skipped), (200_002, 2));
        assert_eq!(report.markers, ["kept"]);
        assert_eq!(report.errors, 0);
        assert_eq!(report.result_code, ResultCode::Unknown);
        assert!(report.truncated);
    }
}
