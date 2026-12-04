//! Run the comparison commands with the campaign process supervisor.

use std::fs::{OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Instant;

use super::{RunOutcome, RunRequest, Runner};
use crate::caps::{Caps, Ended};
use crate::exec::{self, Env};
use crate::files::{open_private, private_dir};
use crate::line_judge::{judge_row, Row, RowInput, RowVerdict};
use crate::verbs::usage;

pub(super) struct LocalRunner {
    state: PathBuf,
    logs: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    _work: tempfile::TempDir,
    _lock: std::fs::File,
}

impl LocalRunner {
    pub(super) fn new(state: &Path, name: &str) -> io::Result<Self> {
        let base = state.join("timing");
        private_dir(&base)?;
        let dir = base.join(name);
        private_dir(&dir)?;
        let lock = open_private(
            &dir.join("pair.lock"),
            OpenOptions::new().write(true).create(true).truncate(false),
        )?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::other("this timing name has an active pair"))
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
        let work = tempfile::Builder::new().prefix("work-").tempdir_in(&dir)?;
        let home = work.path().join("home");
        let tmp = work.path().join("tmp");
        private_dir(&home)?;
        private_dir(&tmp)?;
        let logs = tempfile::Builder::new()
            .prefix("logs-")
            .tempdir_in(&dir)?
            .keep();
        Ok(Self {
            state: state.into(),
            logs,
            home,
            tmp,
            _work: work,
            _lock: lock,
        })
    }
}

impl Runner for LocalRunner {
    fn is_stopping(&self) -> bool {
        crate::STOPPING.load(Ordering::Relaxed)
    }

    fn run(&mut self, request: RunRequest<'_>) -> io::Result<RunOutcome> {
        let path = self
            .logs
            .join(format!("{}-{}.log", request.arm, request.round));
        let relative = path.strip_prefix(&self.state).map_err(io::Error::other)?;
        let log = open_private(&path, OpenOptions::new().write(true).create_new(true))?;
        let env = Env::clean(request.command.env(), &self.home, &self.tmp)
            .map_err(|error| usage(&error))?;
        let caps =
            Caps::new(Some(request.timeout.as_secs()), None).map_err(|error| usage(&error))?;
        let now = Instant::now();
        let mut budget_hit = false;
        let run = exec::run_row_with_stop(
            request.command.argv(),
            request.command.dir(),
            &env,
            &caps,
            &log,
            |_| Ok(()),
            || {
                budget_hit = now.elapsed() >= request.pair_time_left;
                Ok(budget_hit)
            },
        );
        let (elapsed, failure) = match run {
            Ok(run) => {
                let failure = if budget_hit {
                    Some("the pair reached its time limit".into())
                } else {
                    failed(request.command.ok_line(), run.ended, &path)
                };
                (run.elapsed, failure)
            }
            Err(error) => (
                now.elapsed(),
                Some(format!("could not execute the command: {error}")),
            ),
        };
        Ok(RunOutcome {
            elapsed,
            failure,
            log: Some(relative.to_path_buf()),
        })
    }
}

fn failed(rule: Option<&crate::line_judge::PassRule>, ended: Ended, path: &Path) -> Option<String> {
    match ended {
        Ended::Exited(0) => {}
        Ended::Exited(code) => return Some(format!("exit status {code}")),
        Ended::Signaled(signal) => return Some(format!("ended by signal {signal}")),
        Ended::Capped(_) => return Some("timed out".into()),
        Ended::Aborted => return Some("run was stopped".into()),
    }
    let rule = rule?;
    let row = Row {
        pass: Some(rule.clone()),
        ..Row::new("timing")
    };
    match judge_row(
        &row,
        &RowInput {
            exit: ended,
            log_path: path.into(),
        },
    ) {
        RowVerdict::Pass => None,
        RowVerdict::Fail { text, .. } => Some(format!("ok_line {:?}: {text}", rule.source())),
    }
}
