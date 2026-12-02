//! Export a line judgement for the artifacts adapter.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde_json::json;

use crate::caps::Ended;
use crate::files::write_new_private;
use crate::summary::{clean_text, Summary, SummaryRowVerdict};

pub(crate) struct ResultExport {
    path: PathBuf,
    proof_class: String,
}

impl ResultExport {
    pub fn new(path: &str, proof_class: Option<String>, cwd: &Path) -> io::Result<Self> {
        let invalid_path = || usage("--result-json needs a file path inside the working directory");
        let path = Path::new(path);
        let path = path.strip_prefix(cwd).unwrap_or(path);
        let path = path.strip_prefix(".").unwrap_or(path);
        if path.file_name().is_none()
            || path
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(invalid_path());
        }
        let proof_class = proof_class.unwrap_or_else(|| "bot-proven".into());
        if !matches!(
            proof_class.as_str(),
            "bot-proven" | "compiled" | "unit" | "integration" | "container"
        ) {
            return Err(usage("unknown --proof-class"));
        }
        Ok(Self {
            path: path.components().collect(),
            proof_class,
        })
    }

    pub fn write(
        &self,
        cwd: &Path,
        summary: &Summary,
        summary_path: &Path,
        started_ms: u64,
        exit: Ended,
    ) -> io::Result<()> {
        let parent = self.path.parent().expect("a relative file path");
        let base = cwd.canonicalize()?;
        let output_dir = base.join(parent);
        if output_dir.canonicalize()? != output_dir {
            return Err(usage(
                "--result-json must name a directory without symbolic links",
            ));
        }
        let results_file = parent.join(format!("{}.summary.json", summary.run_id));
        if results_file.as_os_str().len() > 1024 {
            return Err(usage("the exported summary path is longer than 1024 bytes"));
        }
        let passed = summary
            .rows
            .iter()
            .filter(|row| row.verdict == SummaryRowVerdict::Pass)
            .count();
        let total = summary.rows.len();
        let exit_code = match exit {
            Ended::Exited(code) => code,
            Ended::Signaled(signal) => 128 + signal,
            Ended::Capped(_) => 124,
            Ended::Aborted => 1,
        };
        let notes = summary
            .rows
            .first()
            .map(|row| clean_text(&row.text))
            .unwrap_or_default();
        let result = json!({
            "schema": 1,
            "suite": summary.campaign,
            "started": started_ms,
            "finished": summary.finished_ms.max(started_ms),
            "exit_code": exit_code,
            "tests": { "total": total, "passed": passed, "failed": total - passed, "errors": 0, "skipped": 0 },
            "results_file": results_file,
            "proof_class": self.proof_class,
            "notes": notes,
        });
        let bytes = serde_json::to_vec_pretty(&result).map_err(io::Error::other)?;
        let copy = base.join(results_file);
        write_new_private(&copy, &fs::read(summary_path)?)?;
        if let Err(error) = write_new_private(&base.join(&self.path), &bytes) {
            let _ = fs::remove_file(copy);
            return Err(error);
        }
        Ok(())
    }
}

fn usage(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, text)
}
