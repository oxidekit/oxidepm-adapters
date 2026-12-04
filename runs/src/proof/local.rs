use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Instant;

use serde_json::json;

use super::{evaluate, ProofResult, RowLog, Spec};
use crate::caps::{CapKind, Caps, Ended, MAX_WALL_SECS};
use crate::exec::{self, Env};
use crate::files::{open_private, private_dir};
use crate::line_judge::RowVerdict;
use crate::record::{now_ms, scope_hash, Identity, Store};
use crate::skeleton::{self, Outcome, Phases, Request, Verdict};
use crate::summary::{write_summary, ProofLevel, Summary, SummaryRow, SummaryVerdict};
use crate::verbs::{finish, log_sha256, usage, Reply};

pub(super) const VERB: &str = "runs-proof";

pub(super) fn run(state: &Path, cwd: &Path, path: &str) -> io::Result<Reply> {
    let (spec, bytes) = Spec::load_bytes(path, cwd)?;
    let store = Store::open(state)?;
    let text = std::str::from_utf8(&bytes).expect("validated UTF-8 spec");
    let request = Request {
        verb: VERB.into(),
        campaign: spec.name.clone(),
        scope_hash: scope_hash(VERB, &spec.name, &cwd.canonicalize()?, &[text.into()]),
        source_id: spec.source.clone(),
        tree_hash: spec.tree.clone(),
        caps: Caps::new(Some(MAX_WALL_SECS), None).map_err(|error| usage(&error))?,
    };
    let mut phases = Local {
        state,
        spec,
        result: None,
        logs: Vec::new(),
        ended_ms: Vec::new(),
    };
    let mut reply = finish(skeleton::execute(&store, request, &mut phases))?;
    if let Some(result) = phases.result {
        let detail = &reply.data["detail"];
        let verdict = if reply.exit_code == 0 {
            SummaryVerdict::Pass
        } else {
            SummaryVerdict::Fail
        };
        let mut text = format!(
            "proof {} {} (bot-proven)\n",
            reply.data["run_id"].as_str().unwrap_or_default(),
            if verdict == SummaryVerdict::Pass {
                "PASS"
            } else {
                "FAIL"
            }
        );
        for (planned, row) in phases.spec.runs.iter().zip(&result.rows) {
            for failure in &row.failures {
                text.push_str(&format!("{}: {}\n", planned.label(), failure.text));
            }
        }
        if let Some((_, evidence)) = reply.text.split_once('\n') {
            text.push_str(evidence);
        }
        if let Some(error) = detail["evidence_error"].as_str() {
            text.push_str(&format!(
                "could not save proof evidence: {}\n",
                crate::summary::clean_text(error)
            ));
        }
        reply.text = text;
        reply.data = json!({
            "run_id": reply.data["run_id"],
            "name": phases.spec.name,
            "proof_level": result.proof_level,
            "verdict": verdict,
            "rows": result.rows,
            "summary": detail["summary"],
            "summary_sha256": detail["summary_sha256"],
            "evidence_error": detail["evidence_error"],
        });
    }
    Ok(reply)
}

struct Local<'a> {
    state: &'a Path,
    spec: Spec,
    result: Option<ProofResult>,
    logs: Vec<RowLog>,
    ended_ms: Vec<u64>,
}

impl Phases for Local<'_> {
    fn preflight(&mut self, _: &Identity) -> Result<(), String> {
        private_dir(&self.state.join("runs/logs")).map_err(|error| error.to_string())
    }

    fn run(&mut self, run: &Identity) -> io::Result<Outcome> {
        let dir = self.state.join("runs/logs");
        let work = tempfile::Builder::new().prefix("proof-").tempdir_in(&dir)?;
        let home = work.path().join("home");
        let tmp = work.path().join("tmp");
        private_dir(&home)?;
        private_dir(&tmp)?;
        let started = Instant::now();
        for (index, row) in self.spec.runs.iter().enumerate() {
            let path = dir.join(format!("{}-{}.log", run.run_id, index + 1));
            let file = open_private(&path, OpenOptions::new().write(true).create_new(true))?;
            let env = Env::clean(&row.env, &home, &tmp).map_err(|error| usage(&error))?;
            let left = run
                .caps
                .wall_secs
                .saturating_sub(started.elapsed().as_secs());
            let exit = if crate::STOPPING.load(Ordering::Relaxed) {
                Ended::Aborted
            } else if left == 0 {
                Ended::Capped(CapKind::Wall)
            } else {
                let caps = Caps::new(Some(row.timeout_secs.min(left)), None)
                    .map_err(|error| usage(&error))?;
                match exec::run_row(&row.argv, &row.dir, &env, &caps, &file, |_| Ok(())) {
                    Ok(result) => result.ended,
                    Err(error) => {
                        // Keep startup diagnostics in the row log.
                        use std::io::Write;
                        writeln!(&file, "could not start the row: {error}")?;
                        Ended::Exited(126)
                    }
                }
            };
            self.logs.push(RowLog {
                id: row.id.clone(),
                profile: row.profile.clone(),
                exit,
                log_path: path,
            });
            self.ended_ms.push(now_ms());
        }
        self.result = Some(evaluate(&self.spec, &self.logs));
        Ok(Outcome {
            ended: Ended::Exited(0),
            detail: json!({"proof_level": ProofLevel::BotProven}),
        })
    }

    fn judge(&mut self, _: &Identity, _: &Outcome) -> Verdict {
        if self.result.as_ref().is_some_and(|result| result.passed) {
            Verdict::Pass
        } else {
            Verdict::Fail("a proof row failed".into())
        }
    }

    fn record_evidence(&mut self, run: &Identity, outcome: &mut Outcome) -> io::Result<()> {
        let result = self
            .result
            .as_ref()
            .ok_or_else(|| io::Error::other("the proof has no evaluated rows"))?;
        let mut rows = Vec::new();
        for (((spec, result), log), &at) in self
            .spec
            .runs
            .iter()
            .zip(&result.rows)
            .zip(&self.logs)
            .zip(&self.ended_ms)
        {
            let path = log
                .log_path
                .strip_prefix(self.state)
                .map_err(io::Error::other)?;
            let verdict = result.verdict();
            let mut row = SummaryRow::new(
                spec.label(),
                &verdict,
                path.to_string_lossy().into_owned(),
                log_sha256(&log.log_path)?,
                at,
            );
            if verdict == RowVerdict::Pass {
                row.text = "the proof expectations passed".into();
            }
            rows.push(row);
        }
        let mut summary = Summary::new(run, rows, vec![], vec![], now_ms());
        summary.proof_level = Some(ProofLevel::BotProven);
        let (path, sha256) = write_summary(&self.state.join("runs"), &summary)?;
        outcome.detail["summary"] =
            json!(path.strip_prefix(self.state).map_err(io::Error::other)?);
        outcome.detail["summary_sha256"] = json!(sha256);
        Ok(())
    }
}
