use std::fmt::Write;
use std::fs;
use std::io;
use std::path::Path;

use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::files::{private_dir, write_new_private};
use crate::line_judge::FailureCode;
use crate::record::{now_ms, Identity, State, Store};
use crate::summary::{write_summary, Summary, SummaryRow, SummaryRowVerdict, SummaryVerdict};
use crate::verbs::Reply;

use super::checks::{Check, Status};
use super::{artifacts, scan, NOTICE};

#[derive(Serialize)]
pub(super) struct Report<'a> {
    schema: &'static str,
    version: u8,
    run_id: &'a str,
    source_id: Option<&'a str>,
    tree_hash: Option<&'a str>,
    readiness: &'static str,
    verdict: SummaryVerdict,
    checks: Vec<Check>,
    scan: scan::Report,
    artifacts: Option<artifacts::Report>,
}

impl<'a> Report<'a> {
    pub fn new(
        identity: &'a Identity,
        checks: Vec<Check>,
        scan: scan::Report,
        artifacts: Option<artifacts::Report>,
    ) -> Self {
        let ready = checks.iter().all(|check| check.status != Status::Fail);
        Self {
            schema: "runs-release-report",
            version: 1,
            run_id: &identity.run_id,
            source_id: identity.source_id.as_deref(),
            tree_hash: identity.tree_hash.as_deref(),
            readiness: if ready { "READY" } else { "NOT READY" },
            verdict: if ready {
                SummaryVerdict::Pass
            } else {
                SummaryVerdict::Fail
            },
            checks,
            scan,
            artifacts,
        }
    }

    pub fn save(self, state: &Path, store: &Store, identity: &Identity) -> io::Result<Reply> {
        let dir = store.dir().join("reports");
        private_dir(&dir)?;
        let path = dir.join(format!("{}.json", self.run_id));
        let report = path.strip_prefix(state).map_err(io::Error::other)?;
        let bytes = serde_json::to_vec_pretty(&self).map_err(io::Error::other)?;
        let report_sha256 = format!("{:x}", Sha256::digest(&bytes));
        let mut text = format!("release preflight {} {}\n", self.run_id, self.readiness);
        let now = now_ms();
        let rows = self
            .checks
            .iter()
            .map(|check| {
                let id = check.id.as_str();
                let status = check.status.as_str();
                let reason = check.note();
                let _ = writeln!(text, "{id} {status} {reason}");
                let failed = check.status == Status::Fail;
                SummaryRow {
                    id: id.into(),
                    area: None,
                    verdict: if failed {
                        SummaryRowVerdict::Fail
                    } else {
                        SummaryRowVerdict::Pass
                    },
                    code: failed.then_some(FailureCode::CheckFailed),
                    text: format!("{status} {}", check.reason),
                    log: report.to_string_lossy().into_owned(),
                    log_sha256: report_sha256.clone(),
                    ended_ms: now,
                }
            })
            .collect();
        self.scan.note(&mut text);
        let summary = Summary::new(identity, rows, vec![], vec![], now);
        let mut data = serde_json::to_value(&self).map_err(io::Error::other)?;
        write_new_private(&path, &bytes)?;
        let (summary_path, summary_sha256) = match write_summary(store.dir(), &summary) {
            Ok(summary) => summary,
            Err(error) => {
                let _ = fs::remove_file(&path);
                return Err(error);
            }
        };
        let summary = summary_path.strip_prefix(state).map_err(io::Error::other)?;
        let passed = self.verdict == SummaryVerdict::Pass;
        let detail = json!({
            "report": report, "report_sha256": report_sha256,
            "summary": summary, "summary_sha256": summary_sha256,
        });
        if let Err(error) = store.append(
            identity,
            if passed { State::Passed } else { State::Failed },
            detail.clone(),
        ) {
            let _ = fs::remove_file(&summary_path);
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        let _ = writeln!(
            text,
            "report {}\n{{\"kind\":\"gate\",\"ref\":{},\"checksum\":{}}}",
            report.display(),
            json!(summary),
            json!(summary_sha256)
        );
        text.push_str(NOTICE);
        data.as_object_mut()
            .unwrap()
            .extend(detail.as_object().unwrap().clone());
        Ok(Reply {
            text,
            data,
            exit_code: i32::from(!passed),
        })
    }
}
