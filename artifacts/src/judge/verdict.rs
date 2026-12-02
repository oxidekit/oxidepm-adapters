use serde::{Deserialize, Serialize};

use super::{JudgeRules, ProofClass, RunResult};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Inconclusive,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    UnreadableResult,
    ResultTooLarge,
    InvalidResult,
    UnreadableRules,
    RulesTooLarge,
    InvalidRules,
    JudgementHistoryUnavailable,
    SuiteMismatch,
    HumanProofClassNotJudged,
    NonzeroExit,
    TooManyFailures,
    TooManyErrors,
    ZeroTests,
    BelowMinimumTotal,
    DroppedTests,
    MissingResultsFile,
    ResultsFileNotRegular,
    UnreadableResultsFile,
    StaleResults,
    SurvivorsReported,
    SurvivorCountNotGiven,
    ManifestRootRequired,
    ManifestEntryMissing,
    ManifestEntryMismatch,
    ManifestUnavailable,
}

impl ReasonCode {
    pub(super) fn text(self) -> &'static str {
        match self {
            Self::UnreadableResult => "run result cannot be read",
            Self::ResultTooLarge => "run result exceeds 256 KiB",
            Self::InvalidResult => "run result does not match the schema",
            Self::UnreadableRules => "judge rules cannot be read",
            Self::RulesTooLarge => "judge rules exceed 16 KiB",
            Self::InvalidRules => "judge rules do not match the schema",
            Self::JudgementHistoryUnavailable => {
                "judgement history could not be verified or updated"
            }
            Self::SuiteMismatch => "result suite does not match the rules",
            Self::HumanProofClassNotJudged => "human proof claims require a person",
            Self::NonzeroExit => "runner exited with a nonzero code",
            Self::TooManyFailures => "failed test count exceeds the limit",
            Self::TooManyErrors => "test error count exceeds the limit",
            Self::ZeroTests => "test total is zero",
            Self::BelowMinimumTotal => "test total is below the minimum",
            Self::DroppedTests => "test total dropped below the allowed baseline",
            Self::MissingResultsFile => "results file is missing",
            Self::ResultsFileNotRegular => {
                "results file is not a regular file beneath the working directory"
            }
            Self::UnreadableResultsFile => "results file cannot be read",
            Self::StaleResults => "stale results",
            Self::SurvivorsReported => "surviving processes were reported",
            Self::SurvivorCountNotGiven => "survivor count not given",
            Self::ManifestRootRequired => "artifact root not given",
            Self::ManifestEntryMissing => "required manifest entry is missing",
            Self::ManifestEntryMismatch => {
                "required manifest file does not match its recorded hash"
            }
            Self::ManifestUnavailable => "required manifest entries could not be checked",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Reason {
    pub code: ReasonCode,
    pub text: String,
}

#[derive(Debug)]
pub struct Judgement {
    pub verdict: Verdict,
    pub reasons: Vec<Reason>,
    pub proof_class: Option<ProofClass>,
}

impl Judgement {
    pub(super) fn stop(
        verdict: Verdict,
        code: ReasonCode,
        proof_class: Option<ProofClass>,
    ) -> Self {
        Self {
            verdict,
            proof_class,
            reasons: vec![Reason {
                code,
                text: code.text().into(),
            }],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileProblem {
    Missing,
    NotRegular,
    Unreadable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManifestCheck {
    Matches,
    RootRequired,
    Missing,
    Mismatch,
    Unavailable,
}

pub trait FileFacts {
    fn results_mtime(&mut self, path: &str) -> Result<i128, FileProblem>;
    fn manifest_entries(&mut self, paths: &[String]) -> ManifestCheck;
}

pub fn evaluate(
    result: &RunResult,
    rules: &JudgeRules,
    last_pass: Option<u64>,
    facts: &mut impl FileFacts,
) -> Judgement {
    use ReasonCode::*;
    use Verdict::{Fail, Inconclusive};

    let proof_class = (result.proof_class <= ProofClass::Container)
        .then(|| result.proof_class.min(rules.max_proof_class));
    let fail = |code| Judgement::stop(Fail, code, proof_class);
    let inconclusive = |code| Judgement::stop(Inconclusive, code, proof_class);
    let counts = &result.tests;
    if result.suite != rules.suite {
        return inconclusive(SuiteMismatch);
    }
    if proof_class.is_none() {
        return inconclusive(HumanProofClassNotJudged);
    }
    if result.exit_code != 0 {
        return fail(NonzeroExit);
    }
    if counts.failed > rules.max_failed {
        return fail(TooManyFailures);
    }
    if counts.errors > rules.max_errors {
        return fail(TooManyErrors);
    }
    if counts.total == 0 {
        return fail(ZeroTests);
    }
    if rules.min_total.is_some_and(|min| counts.total < min) {
        return fail(BelowMinimumTotal);
    }
    if rules.no_drop_below_last_pass
        && last_pass.is_some_and(|baseline| {
            u128::from(counts.total) * 100
                < u128::from(baseline) * (100 - u128::from(rules.allow_drop_percent))
        })
    {
        return fail(DroppedTests);
    }

    let file_required = rules.results_file_required || rules.results_newer_than_start;
    let mtime = result
        .results_file
        .as_deref()
        .map_or(Err(FileProblem::Missing), |path| facts.results_mtime(path));
    match mtime {
        Err(FileProblem::Missing) if file_required => return inconclusive(MissingResultsFile),
        Err(FileProblem::NotRegular) => return inconclusive(ResultsFileNotRegular),
        Err(FileProblem::Unreadable) => return inconclusive(UnreadableResultsFile),
        Ok(mtime) if rules.results_newer_than_start && mtime < i128::from(result.started) => {
            return fail(StaleResults);
        }
        _ => {}
    }
    match result.survivors {
        Some(count) if count > 0 => return fail(SurvivorsReported),
        None if rules.no_survivors => return inconclusive(SurvivorCountNotGiven),
        _ => {}
    }
    if !rules.required_manifest_entries.is_empty() {
        match facts.manifest_entries(&rules.required_manifest_entries) {
            ManifestCheck::Matches => {}
            ManifestCheck::RootRequired => return inconclusive(ManifestRootRequired),
            ManifestCheck::Missing => return fail(ManifestEntryMissing),
            ManifestCheck::Mismatch => return fail(ManifestEntryMismatch),
            ManifestCheck::Unavailable => return inconclusive(ManifestUnavailable),
        }
    }
    Judgement {
        verdict: Verdict::Pass,
        proof_class,
        reasons: Vec::new(),
    }
}
