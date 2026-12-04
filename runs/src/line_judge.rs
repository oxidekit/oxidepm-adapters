//! Judge a run from its exit status and bounded reads of its log.

use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::caps::Ended;

const MAX_PATTERN_CHARS: usize = 256;
pub(crate) const MAX_LINE_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_SCAN_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct PassRule(Regex);

impl PassRule {
    pub fn new(source: &str) -> io::Result<Self> {
        bounded_pattern(source).map(Self)
    }

    pub fn source(&self) -> &str {
        self.0.as_str()
    }
}

pub(crate) fn bounded_pattern(source: &str) -> io::Result<Regex> {
    if source.chars().nth(MAX_PATTERN_CHARS).is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("a line pattern can have at most {MAX_PATTERN_CHARS} characters"),
        ));
    }
    RegexBuilder::new(source)
        .size_limit(1024 * 1024)
        .dfa_size_limit(4 * 1024 * 1024)
        .build()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

#[derive(Debug, Clone)]
pub struct Row {
    pub id: String,
    pub pass: Option<PassRule>,
    pub forbid: Vec<PassRule>,
    pub min_pass_count: u32,
}

impl Row {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            pass: None,
            forbid: Vec::new(),
            min_pass_count: 1,
        }
    }
}

#[derive(Debug)]
pub struct RowInput {
    pub exit: Ended,
    pub log_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCode {
    NoPassLineDeclared,
    PassLineMissing,
    ForbiddenLine,
    NonzeroExit,
    Signaled,
    Capped,
    Aborted,
    ProtectedPathChanged,
    ProofCountMismatch,
    ProofOrderMismatch,
    ProofLogMissing,
    ProofLogIncomplete,
    CloneFailed,
    TreeMismatch,
    DirtyAfterSmoke,
    ScanHits,
    CheckFailed,
    CleanupFailed,
}

impl FailureCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoPassLineDeclared => "no_pass_line_declared",
            Self::PassLineMissing => "pass_line_missing",
            Self::ForbiddenLine => "forbidden_line",
            Self::NonzeroExit => "nonzero_exit",
            Self::Signaled => "signaled",
            Self::Capped => "capped",
            Self::Aborted => "aborted",
            Self::ProtectedPathChanged => "protected_path_changed",
            Self::ProofCountMismatch => "proof_count_mismatch",
            Self::ProofOrderMismatch => "proof_order_mismatch",
            Self::ProofLogMissing => "proof_log_missing",
            Self::ProofLogIncomplete => "proof_log_incomplete",
            Self::CloneFailed => "clone_failed",
            Self::TreeMismatch => "tree_mismatch",
            Self::DirtyAfterSmoke => "dirty_after_smoke",
            Self::ScanHits => "scan_hits",
            Self::CheckFailed => "check_failed",
            Self::CleanupFailed => "cleanup_failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowVerdict {
    Pass,
    Fail { code: FailureCode, text: String },
}

impl RowVerdict {
    pub fn code(&self) -> Option<FailureCode> {
        match self {
            Self::Pass => None,
            Self::Fail { code, .. } => Some(*code),
        }
    }
}

fn fail(code: FailureCode, text: impl Into<String>) -> RowVerdict {
    RowVerdict::Fail {
        code,
        text: text.into(),
    }
}

pub(crate) fn judge_exit(exit: Ended) -> Option<RowVerdict> {
    Some(match exit {
        Ended::Capped(kind) => fail(FailureCode::Capped, format!("{} cap reached", kind.name())),
        Ended::Aborted => fail(FailureCode::Aborted, "the adapter was stopping"),
        Ended::Signaled(signal) => fail(
            FailureCode::Signaled,
            format!("the program was ended by signal {signal}"),
        ),
        Ended::Exited(0) => return None,
        Ended::Exited(code) => fail(
            FailureCode::NonzeroExit,
            format!("the program exited with code {code}"),
        ),
    })
}

pub fn judge_row(row: &Row, input: &RowInput) -> RowVerdict {
    judge_exit(input.exit).unwrap_or_else(|| {
        judge_log(row, input).unwrap_or_else(|_| {
            if row.pass.is_none() {
                no_pass_rule()
            } else {
                fail(
                    FailureCode::PassLineMissing,
                    "the log could not be read to judge the pass line",
                )
            }
        })
    })
}

/// Scan bounded line prefixes. Return whether every line was read in full.
pub(crate) fn scan_log(
    path: &Path,
    mut visit: impl FnMut(usize, &str) -> bool,
) -> io::Result<bool> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("the log is not a regular file"));
    }
    let mut complete = metadata.len() <= MAX_SCAN_BYTES;
    let mut reader = BufReader::new(file.take(MAX_SCAN_BYTES));
    let mut line = Vec::new();
    let mut line_no = 0;
    while (&mut reader)
        .take(MAX_LINE_BYTES + 1)
        .read_until(b'\n', &mut line)?
        != 0
    {
        line_no += 1;
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        } else if line.len() as u64 > MAX_LINE_BYTES {
            complete = false;
            reader.skip_until(b'\n')?;
        }
        line.truncate(MAX_LINE_BYTES as usize);
        if !visit(line_no, &String::from_utf8_lossy(&line)) {
            return Ok(false);
        }
        line.clear();
    }
    Ok(complete)
}

fn judge_log(row: &Row, input: &RowInput) -> io::Result<RowVerdict> {
    let mut matches = 0;
    let needs = row.min_pass_count.max(1);
    let mut forbidden = None;
    if row.pass.is_some() || !row.forbid.is_empty() {
        scan_log(&input.log_path, |line_no, text| {
            if row.forbid.iter().any(|rule| rule.0.is_match(text)) {
                forbidden = Some(line_no);
                return false;
            }
            if matches < needs && row.pass.as_ref().is_some_and(|rule| rule.0.is_match(text)) {
                matches += 1;
            }
            true
        })?;
    }
    if let Some(line_no) = forbidden {
        return Ok(fail(
            FailureCode::ForbiddenLine,
            format!("a forbidden pattern matched log line {line_no}"),
        ));
    }

    Ok(if row.pass.is_none() {
        no_pass_rule()
    } else if matches < needs {
        fail(
            FailureCode::PassLineMissing,
            format!("the pass pattern matched {matches} of {needs} required log lines"),
        )
    } else {
        RowVerdict::Pass
    })
}

fn no_pass_rule() -> RowVerdict {
    fail(FailureCode::NoPassLineDeclared, "no pass line was declared")
}
