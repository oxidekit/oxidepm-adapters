use std::io;
use std::path::Path;

use oxidepm_adapter_proto::messages::OutputStream;
use oxidepm_adapter_runs_kit::approval::HostCall;
use serde_json::{json, Value};

use crate::journal::{Journal, Phase};
use crate::plan::snapshots;
use crate::project::Project;
use crate::recovery::{Files, Next};
use crate::swap::sibling_path;
use crate::Emit;

pub(crate) fn build(host: &dyn HostCall, state: &Path, name: &str) -> io::Result<(i32, Value)> {
    let history = Journal::read(state, name)?;
    let mut counts = Counts::default();
    let mut rows = Vec::new();
    let mut note = None;
    if let Some(rollout) = history.rollout {
        let project = Project::open(&rollout.root);
        let apps = snapshots(host).unwrap_or_default();
        for (item, progress) in rollout.instances.iter().zip(history.progress) {
            let phase = progress.phase;
            let app_state = apps
                .iter()
                .find(|app| app.id == item.id && app.name == item.app)
                .map_or("unknown", |app| app.state.as_str());
            let previous = sibling_path(&item.target, ".prev-", name);
            let staged = sibling_path(&item.target, ".new-", name);
            let observed = project
                .as_ref()
                .map_err(|error| io::Error::other(error.to_string()))
                .and_then(|project| Files::read(&project.entry(&item.target)?, name, phase));
            let (status, reason) = match observed {
                Ok(files) => {
                    let sha = files.target.as_deref();
                    if matches!(phase, Phase::RollbackFailed | Phase::SwapFailed) {
                        counts.failed += 1;
                        (
                            "failed",
                            progress
                                .reason
                                .or_else(|| Some("the recorded file operation failed".into())),
                        )
                    } else if phase == Phase::Skipped
                        && item.skipped
                        && sha == Some(&rollout.new_sha256)
                    {
                        ("skipped", None)
                    } else if phase == Phase::RolledBack && sha == Some(&item.old_sha256) {
                        counts.rolled_back += 1;
                        ("rolled_back", None)
                    } else if phase == Phase::Passed && sha == Some(&rollout.new_sha256) {
                        counts.upgraded += 1;
                        ("upgraded", None)
                    } else {
                        match files.next(item, &progress, &rollout.new_sha256, name) {
                            Ok(Next::Start) => {
                                counts.untouched += 1;
                                ("untouched", None)
                            }
                            Ok(_) => {
                                counts.pending += 1;
                                ("pending", Some("resume the interrupted upgrade".into()))
                            }
                            Err(_) => {
                                counts.failed += 1;
                                let reason = if sha.is_some_and(|sha| {
                                    sha != item.old_sha256 && sha != rollout.new_sha256
                                }) {
                                    "target SHA-256 matches neither the old nor the new file"
                                } else {
                                    "files and journal state disagree"
                                };
                                ("failed", Some(reason.into()))
                            }
                        }
                    }
                }
                Err(error) => {
                    counts.failed += 1;
                    (
                        "failed",
                        Some(format!("cannot inspect upgrade files: {error}")),
                    )
                }
            };
            let files = if matches!(status, "failed" | "pending") {
                json!([item.target, previous, staged])
            } else {
                Value::Null
            };
            rows.push(json!({
                "app": item.app,
                "state": status,
                "app_state": app_state,
                "old_sha8": item.old_sha256.get(..8),
                "new_sha8": rollout.new_sha256.get(..8),
                "files": files,
                "reason": reason,
            }));
        }
    } else {
        counts.failed += 1;
        note = Some(if history.last.is_some() {
            "The journal predates per-instance reports. Inspect its last entry and verify the target and previous files."
        } else {
            "No complete rollout was recorded."
        });
    }
    let (code, summary) = counts.summary();
    Ok((
        code,
        json!({
            "name": name,
            "journal": Journal::path(state, name),
            "last": history.last,
            "summary": summary,
            "instances": rows,
            "pending": counts.pending,
            "note": note,
        }),
    ))
}

#[derive(Default)]
struct Counts {
    upgraded: usize,
    rolled_back: usize,
    untouched: usize,
    pending: usize,
    failed: usize,
}

impl Counts {
    fn summary(&self) -> (i32, String) {
        if self.failed > 0 {
            (1, "FAILED".into())
        } else if self.rolled_back + self.untouched + self.pending > 0 {
            (
                1,
                format!(
                    "PARTIAL: {} upgraded, {} rolled back, {} untouched",
                    self.upgraded, self.rolled_back, self.untouched
                ),
            )
        } else {
            (0, "ALL UPGRADED".into())
        }
    }
}

pub(crate) fn print(report: &Value, emit: &mut Emit<'_>) {
    let mut lines = vec![report["summary"].as_str().unwrap_or("FAILED").to_owned()];
    if let Some(rows) = report["instances"].as_array() {
        for row in rows {
            let mut line = format!(
                "{}: {} ({} -> {}, app {})",
                row["app"].as_str().unwrap_or_default(),
                row["state"].as_str().unwrap_or_default(),
                row["old_sha8"].as_str().unwrap_or_default(),
                row["new_sha8"].as_str().unwrap_or_default(),
                row["app_state"].as_str().unwrap_or_default()
            );
            if let Some(reason) = row["reason"].as_str() {
                line.push_str(&format!(": {reason} ({})", row["files"]));
            }
            lines.push(line);
        }
    }
    if let Some(note) = report["note"].as_str() {
        lines.push(note.into());
        if !report["last"].is_null() {
            lines.push(report["last"].to_string());
        }
    }
    lines.push(format!(
        "Journal: {}",
        report["journal"].as_str().unwrap_or_default()
    ));
    emit(OutputStream::Stdout, &lines.join("\n"));
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::journal::Rollout;
    use crate::plan::{GateMode, Instance};
    use crate::project::sha256;

    struct EmptyHost;

    impl HostCall for EmptyHost {
        fn request(&self, _body: Value) -> io::Result<Value> {
            Ok(json!({"type": "status_snapshot", "apps": []}))
        }
    }

    #[test]
    fn status_reports_incomplete_when_skipped_instance_is_unstarted() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        fs::write(root.path().join("worker"), b"already-new").unwrap();
        let project = Project::open(root.path()).unwrap();
        let target = project.path("worker", false).unwrap();
        let new_sha = sha256(&mut project.entry(&target).unwrap().open().unwrap()).unwrap();
        let rollout = Rollout {
            root: project.root().to_path_buf(),
            new_sha256: new_sha.clone(),
            instances: vec![Instance {
                app: "worker".into(),
                target: target.clone(),
                artifact: project.root().join("artifact"),
                old_sha256: new_sha.clone(),
                skipped: true,
                gate: GateMode::ProcessOnly,
                id: 1,
            }],
        };

        let mut journal = Journal::open(state.path(), "release").unwrap();
        journal
            .append(json!({
                "run_id": "run-1",
                "step": "started",
                "rollout": rollout,
            }))
            .unwrap();

        let (code, report) = build(&EmptyHost, state.path(), "release").unwrap();
        assert_eq!(code, 1, "{report}");
        assert_ne!(report["summary"], "ALL UPGRADED", "{report}");
        assert_eq!(report["instances"][0]["state"], "untouched", "{report}");

        journal
            .append(json!({
                "run_id": "run-1",
                "instance": 0,
                "app": "worker",
                "target": target,
                "step": "skipped",
                "old_sha256": new_sha,
            }))
            .unwrap();

        let (code, report) = build(&EmptyHost, state.path(), "release").unwrap();
        assert_eq!(code, 0, "{report}");
        assert_eq!(report["summary"], "ALL UPGRADED", "{report}");
        assert_eq!(report["instances"][0]["state"], "skipped", "{report}");
    }
}
