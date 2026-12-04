//! The versioned summary of a run's line judgements.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::files::{private_dir, write_new_private};
use crate::line_judge::{FailureCode, RowVerdict};
use crate::record::Identity;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SummaryVerdict {
    #[serde(rename = "PASS")]
    Pass,
    #[serde(rename = "FAIL")]
    Fail,
    #[serde(rename = "PARTIAL PASS")]
    PartialPass,
    #[serde(rename = "CAPPED")]
    Capped,
    #[serde(rename = "STOPPED")]
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum SummaryRowVerdict {
    Pass,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryRow {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    pub verdict: SummaryRowVerdict,
    pub code: Option<FailureCode>,
    pub text: String,
    pub log: String,
    pub log_sha256: String,
    pub ended_ms: u64,
}

impl SummaryRow {
    pub fn new(
        id: String,
        verdict: &RowVerdict,
        log: String,
        log_sha256: String,
        ended_ms: u64,
    ) -> Self {
        let (verdict, code, text) = match verdict {
            RowVerdict::Pass => (
                SummaryRowVerdict::Pass,
                None,
                "the pass pattern matched".into(),
            ),
            RowVerdict::Fail { code, text } => (SummaryRowVerdict::Fail, Some(*code), text.clone()),
        };
        Self {
            id,
            area: None,
            verdict,
            code,
            text,
            log,
            log_sha256,
            ended_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProofLevel {
    BotProven,
    PlayerSeen,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    schema: String,
    version: u32,
    pub run_id: String,
    pub campaign: String,
    pub source_id: Option<String>,
    pub tree_hash: Option<String>,
    pub verdict: SummaryVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof_level: Option<ProofLevel>,
    pub rows: Vec<SummaryRow>,
    pub areas_declared: Vec<String>,
    pub areas_covered: Vec<String>,
    pub finished_ms: u64,
}

impl Summary {
    pub fn new(
        run: &Identity,
        rows: Vec<SummaryRow>,
        areas_declared: Vec<String>,
        areas_covered: Vec<String>,
        finished_ms: u64,
    ) -> Self {
        Self {
            schema: "runs-summary".into(),
            version: 1,
            run_id: run.run_id.clone(),
            campaign: run.campaign.clone(),
            source_id: run.source_id.clone(),
            tree_hash: run.tree_hash.clone(),
            verdict: Self::verdict_from_rows(&rows, &areas_declared, &areas_covered),
            proof_level: None,
            rows,
            areas_declared,
            areas_covered,
            finished_ms,
        }
    }

    pub fn verdict_from_rows(
        rows: &[SummaryRow],
        declared: &[String],
        covered: &[String],
    ) -> SummaryVerdict {
        if rows.is_empty()
            || rows
                .iter()
                .any(|row| row.verdict == SummaryRowVerdict::Fail)
        {
            return SummaryVerdict::Fail;
        }
        let declared: BTreeSet<_> = declared.iter().collect();
        let covered: BTreeSet<_> = covered.iter().collect();
        if covered == declared {
            SummaryVerdict::Pass
        } else if covered.is_subset(&declared) {
            SummaryVerdict::PartialPass
        } else {
            SummaryVerdict::Fail
        }
    }
}

pub(crate) fn clean_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
        .take(200)
        .collect()
}

/// Write a new summary under the store, and return the path and the hash of the file.
pub fn write_summary(store_dir: &Path, summary: &Summary) -> io::Result<(PathBuf, String)> {
    let mut summary = summary.clone();
    summary.verdict = Summary::verdict_from_rows(
        &summary.rows,
        &summary.areas_declared,
        &summary.areas_covered,
    );
    write_summary_file(store_dir, &summary)
}

pub(crate) fn write_summary_file(
    store_dir: &Path,
    summary: &Summary,
) -> io::Result<(PathBuf, String)> {
    let id = &summary.run_id;
    if !crate::skeleton::valid_campaign(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid run id",
        ));
    }
    let dir = store_dir.join("summaries");
    private_dir(&dir)?;
    let path = dir.join(format!("{id}.json"));
    let mut summary = summary.clone();
    summary.schema = "runs-summary".into();
    summary.version = 1;
    for row in &mut summary.rows {
        row.text = clean_text(&row.text);
    }
    let bytes = serde_json::to_vec_pretty(&summary).map_err(io::Error::other)?;
    write_new_private(&path, &bytes)?;
    Ok((path, format!("{:x}", Sha256::digest(&bytes))))
}

#[cfg(test)]
mod tests {
    use super::clean_text;

    #[test]
    fn text_removes_controls_before_counting_characters() {
        let text = format!("\u{1b}[31m\u{009b}a\t\u{2028}{}", "é".repeat(220));
        let clean = clean_text(&text);
        assert_eq!(clean.chars().count(), 200);
        assert!(clean.chars().all(|c| !c.is_control() && c != '\u{2028}'));
    }
}
