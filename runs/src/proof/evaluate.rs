use std::path::PathBuf;

use serde::Serialize;

use super::spec::{PlannedRow, Rule, Spec};
use crate::caps::Ended;
use crate::line_judge::{judge_exit, scan_log, FailureCode, RowVerdict};

/// A completed command and its combined stdout and stderr log.
#[derive(Debug)]
pub struct RowLog {
    pub id: String,
    pub profile: Option<String>,
    pub exit: Ended,
    pub log_path: PathBuf,
}

#[derive(Debug, Serialize)]
pub struct ProofResult {
    pub proof_level: &'static str,
    pub passed: bool,
    pub rows: Vec<RowResult>,
}

#[derive(Debug, Serialize)]
pub struct RowResult {
    pub id: String,
    pub profile: Option<String>,
    pub failures: Vec<Failure>,
}

#[derive(Debug, Serialize)]
pub struct Failure {
    pub code: FailureCode,
    pub expect_id: Option<String>,
    pub pattern_index: Option<usize>,
    pub text: String,
}

impl RowResult {
    pub(super) fn verdict(&self) -> RowVerdict {
        match self.failures.first() {
            Some(failure) => RowVerdict::Fail {
                code: failure.code,
                text: failure.text.clone(),
            },
            None => RowVerdict::Pass,
        }
    }
}

impl Failure {
    fn row(code: FailureCode, text: impl Into<String>) -> Self {
        Self {
            code,
            expect_id: None,
            pattern_index: None,
            text: text.into(),
        }
    }
}

#[derive(Clone, Default)]
struct Matches {
    first: Option<usize>,
    count: usize,
}

/// Evaluate each expected row and profile against its completed log.
pub fn evaluate(spec: &Spec, logs: &[RowLog]) -> ProofResult {
    let rows: Vec<RowResult> = spec
        .runs
        .iter()
        .map(|row| RowResult {
            id: row.id.clone(),
            profile: row.profile.clone(),
            failures: evaluate_row(spec, row, logs),
        })
        .collect();
    ProofResult {
        proof_level: "bot-proven",
        passed: rows.iter().all(|row| row.failures.is_empty()),
        rows,
    }
}

fn evaluate_row(spec: &Spec, row: &PlannedRow, logs: &[RowLog]) -> Vec<Failure> {
    let mut matching = logs
        .iter()
        .filter(|log| log.id == row.id && log.profile == row.profile);
    let Some(log) = matching.next() else {
        return vec![Failure::row(
            FailureCode::ProofLogMissing,
            "the row log is missing",
        )];
    };
    if matching.next().is_some() {
        return vec![Failure::row(
            FailureCode::ProofLogMissing,
            "the row has more than one log",
        )];
    }
    let mut failures = Vec::new();
    if let Some(RowVerdict::Fail { code, text }) = judge_exit(log.exit) {
        failures.push(Failure::row(code, text));
    }
    if !row
        .expects
        .iter()
        .any(|&index| matches!(spec.expects[index].rule, Rule::Must))
    {
        failures.push(Failure::row(
            FailureCode::NoPassLineDeclared,
            "no pass line was declared",
        ));
    }
    if !failures.is_empty() {
        return failures;
    }

    let mut matched = vec![Matches::default(); spec.expects.len()];
    let scan = scan_log(&log.log_path, |line_no, line| {
        for &index in &row.expects {
            let expect = &spec.expects[index];
            let stats = &mut matched[index];
            if stats.count != 0 && !matches!(expect.rule, Rule::Count { .. }) {
                continue;
            }
            if expect.matcher.matches(line) {
                stats.first.get_or_insert(line_no);
                stats.count += 1;
            }
        }
        true
    });
    if !matches!(scan, Ok(true)) {
        return vec![Failure::row(
            FailureCode::ProofLogIncomplete,
            "the log could not be read within the scan limits",
        )];
    }

    for &index in &row.expects {
        let expect = &spec.expects[index];
        let stats = &matched[index];
        let code = match expect.rule {
            Rule::Must if stats.count == 0 => FailureCode::PassLineMissing,
            Rule::MustNot if stats.count > 0 => FailureCode::ForbiddenLine,
            Rule::Count { min, max } if !(min..=max).contains(&stats.count) => {
                FailureCode::ProofCountMismatch
            }
            Rule::Order { after } if !matches!((matched[after].first, stats.first), (Some(a), Some(b)) if a < b) => {
                FailureCode::ProofOrderMismatch
            }
            _ => continue,
        };
        let pattern_index = index + 1;
        failures.push(Failure {
            code,
            expect_id: Some(expect.id.clone()),
            pattern_index: Some(pattern_index),
            text: format!(
                "expect {} (pattern {pattern_index}): {}",
                expect.id,
                code.as_str()
            ),
        });
    }
    failures
}
