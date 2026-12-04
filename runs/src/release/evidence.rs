use std::collections::BTreeSet;

use serde_json::Value;

use crate::skeleton::valid_campaign;
use crate::summary::{Summary, SummaryRowVerdict, SummaryVerdict};

use super::{git::Snapshot, paths::Location};

const MAX_SUMMARY_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Problem {
    Missing,
    Invalid,
    Stale,
    Partial,
    Failed,
    Unfinished,
}

impl Problem {
    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "missing_summary",
            Self::Invalid => "invalid_summary",
            Self::Stale => "stale_summary",
            Self::Partial => "partial",
            Self::Failed => "failed_summary",
            Self::Unfinished => "unfinished_summary",
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::Missing => "a required summary is missing",
            Self::Invalid => "a required summary has invalid or inconsistent evidence",
            Self::Stale => "a required summary is for a different commit or tree",
            Self::Partial => "a required summary has only partial coverage",
            Self::Failed => "a required summary records a failure",
            Self::Unfinished => "a required summary records an unfinished run",
        }
    }
}

pub(super) fn verify(path: &Location, snapshot: &Snapshot, fresh: bool) -> Result<(), Problem> {
    let bytes = path.read(MAX_SUMMARY_BYTES).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Problem::Missing
        } else {
            Problem::Invalid
        }
    })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| Problem::Invalid)?;
    let summary: Summary = serde_json::from_slice(&bytes).map_err(|_| Problem::Invalid)?;

    // A round trip catches unknown properties and omitted required nullable fields.
    if value["schema"] != "runs-summary"
        || value["version"] != 1
        || serde_json::to_value(&summary).map_err(|_| Problem::Invalid)? != value
        || !valid_campaign(&summary.run_id)
        || summary.rows.is_empty()
        || summary.rows.iter().any(|row| {
            row.log_sha256.len() != 64
                || !row
                    .log_sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || row.text.chars().nth(200).is_some()
                || row.id.is_empty()
                || row.log.is_empty()
                || (row.verdict == SummaryRowVerdict::Pass) != row.code.is_none()
                || row.ended_ms > summary.finished_ms
        })
    {
        return Err(Problem::Invalid);
    }

    let calculated = Summary::verdict_from_rows(
        &summary.rows,
        &summary.areas_declared,
        &summary.areas_covered,
    );
    let verdict = match summary.verdict {
        SummaryVerdict::Pass | SummaryVerdict::PartialPass | SummaryVerdict::Fail
            if summary.verdict != calculated =>
        {
            return Err(Problem::Invalid)
        }
        SummaryVerdict::Pass | SummaryVerdict::PartialPass => {
            let covered: BTreeSet<_> = summary.areas_covered.iter().map(String::as_str).collect();
            let row_areas: BTreeSet<_> = summary
                .rows
                .iter()
                .filter_map(|row| row.area.as_deref())
                .collect();
            if covered != row_areas {
                return Err(Problem::Invalid);
            }
            summary.verdict
        }
        _ => summary.verdict,
    };

    if summary.source_id.as_deref() != Some(snapshot.commit.as_str())
        || summary.tree_hash.as_deref() != Some(snapshot.tree.as_str())
    {
        return Err(Problem::Stale);
    }
    match verdict {
        SummaryVerdict::PartialPass => Err(Problem::Partial),
        SummaryVerdict::Fail => Err(Problem::Failed),
        SummaryVerdict::Capped | SummaryVerdict::Stopped => Err(Problem::Unfinished),
        SummaryVerdict::Pass => {
            if fresh && (!summary.areas_covered.is_empty() || !fresh_rows(&summary)) {
                return Err(Problem::Invalid);
            }
            Ok(())
        }
    }
}

fn fresh_rows(summary: &Summary) -> bool {
    // The first check verifies the clone identity; the final two check its status and scan.
    matches!(
        summary.rows.as_slice(),
        [clone, smoke @ .., status, scan]
            if clone.id == "clone" && !smoke.is_empty() && status.id == "status" && scan.id == "scan"
    )
}
