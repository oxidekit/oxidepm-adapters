//! Check a runner's result against the conditions for accepting it.

mod command;
mod history;
mod rules;
mod verdict;

pub(crate) use command::execute;
pub use rules::JudgeRules;
pub use verdict::{
    evaluate, FileFacts, FileProblem, Judgement, ManifestCheck, Reason, ReasonCode, Verdict,
};

use serde::{Deserialize, Deserializer};

use crate::manifest::rows::{normalize_path, token};

pub use crate::manifest::rows::ProofClass;

const MAX_RESULT_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputError {
    TooLarge,
    Invalid,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunResult {
    pub schema: u64,
    pub suite: String,
    pub started: u64,
    pub finished: u64,
    pub exit_code: i32,
    pub tests: TestCounts,
    #[serde(default, deserialize_with = "present")]
    pub results_file: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub survivors: Option<u64>,
    pub proof_class: ProofClass,
    #[serde(default, deserialize_with = "present")]
    pub notes: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestCounts {
    pub total: u64,
    pub passed: u64,
    pub failed: u64,
    pub errors: u64,
    pub skipped: u64,
}

impl RunResult {
    pub fn parse(bytes: &[u8]) -> Result<Self, InputError> {
        if bytes.len() > MAX_RESULT_BYTES {
            return Err(InputError::TooLarge);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| InputError::Invalid)?;
        let mut result: Self = serde_json::from_str(text).map_err(|_| InputError::Invalid)?;
        let counts = &result.tests;
        let sum: u128 = [counts.passed, counts.failed, counts.errors, counts.skipped]
            .into_iter()
            .map(u128::from)
            .sum();
        if result.schema != 1
            || result.finished < result.started
            || sum != u128::from(counts.total)
            || result.notes.as_deref().is_some_and(|note| {
                note.chars()
                    .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
            })
        {
            return Err(InputError::Invalid);
        }
        token(&result.suite, "suite", 64).map_err(|_| InputError::Invalid)?;
        if let Some(path) = &mut result.results_file {
            *path = normalize_path(path).map_err(|_| InputError::Invalid)?;
        }
        Ok(result)
    }
}

// A field marked optional may be omitted. When present it must have its stated type.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}
