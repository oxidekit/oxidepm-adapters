use std::fmt::Write as _;
use std::path::PathBuf;

use oxidepm_adapter_runs::caps::Ended;
use oxidepm_adapter_runs::summary::{SummaryRow, SummaryRowVerdict, SummaryVerdict};
use serde::Serialize;

use crate::{Architecture, Execution, Step};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CellVerdict {
    Pass,
    Fail,
    NotRun,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum Cleanup {
    NotCreated,
    Removed,
    Failed { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepExit {
    Exited { code: i32 },
    Signaled { signal: i32 },
    Capped { cap: &'static str },
    Aborted,
}

impl From<Ended> for StepExit {
    fn from(ended: Ended) -> Self {
        match ended {
            Ended::Exited(code) => Self::Exited { code },
            Ended::Signaled(signal) => Self::Signaled { signal },
            Ended::Capped(cap) => Self::Capped { cap: cap.name() },
            Ended::Aborted => Self::Aborted,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StepOutcome {
    pub exit: StepExit,
    pub evidence: SummaryRow,
}

#[derive(Debug, Serialize)]
pub struct StepResult {
    pub step: Step,
    pub outcome: Option<StepOutcome>,
}

#[derive(Debug, Serialize)]
pub struct CellResult {
    pub id: String,
    pub architecture: Architecture,
    pub execution: Option<Execution>,
    pub container_id: Option<String>,
    pub verdict: CellVerdict,
    pub reason: Option<String>,
    pub steps: Vec<StepResult>,
    pub cleanup: Cleanup,
}

#[derive(Debug, Serialize)]
pub struct SummaryEvidence {
    pub file: String,
    pub sha256: String,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub run_id: String,
    pub name: String,
    pub verdict: SummaryVerdict,
    pub cells: Vec<CellResult>,
    pub summary: SummaryEvidence,
    #[serde(skip)]
    pub evidence_dir: PathBuf,
}

impl Report {
    /// A tab-separated grid in specification order.
    pub fn table(&self) -> String {
        let mut text = String::from("cell\tarch\texecution\tverdict");
        if let Some(cell) = self.cells.first() {
            for result in &cell.steps {
                write!(text, "\t{}", result.step.as_str()).unwrap();
            }
        }
        text.push('\n');
        for cell in &self.cells {
            let arch = match cell.architecture {
                Architecture::X86_64 => "x86_64",
                Architecture::Aarch64 => "aarch64",
            };
            let execution = match cell.execution {
                Some(Execution::Native) => "native",
                Some(Execution::Emulated) => "emulated",
                None => "not-run",
            };
            let verdict = match cell.verdict {
                CellVerdict::Pass => "PASS",
                CellVerdict::Fail => "FAIL",
                CellVerdict::NotRun => "not-run",
            };
            write!(text, "{}\t{arch}\t{execution}\t{verdict}", cell.id).unwrap();
            for result in &cell.steps {
                let verdict = match &result.outcome {
                    Some(outcome) if outcome.evidence.verdict == SummaryRowVerdict::Pass => "PASS",
                    Some(_) => "FAIL",
                    None => "skipped",
                };
                write!(text, "\t{verdict}").unwrap();
            }
            text.push('\n');
        }
        let verdict = match self.verdict {
            SummaryVerdict::Pass => "PASS",
            SummaryVerdict::PartialPass => "PARTIAL PASS",
            SummaryVerdict::Fail => "FAIL",
            SummaryVerdict::Capped => "CAPPED",
            SummaryVerdict::Stopped => "STOPPED",
        };
        writeln!(text, "{verdict}").unwrap();
        text
    }
}
