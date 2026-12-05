//! Durable per-upgrade events, in instance order.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use oxidepm_adapter_runs::record::now_ms;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::plan::Instance;
use crate::spec::invalid;

pub(crate) struct Journal {
    file: File,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Rollout {
    pub root: PathBuf,
    pub new_sha256: String,
    pub instances: Vec<Instance>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Phase {
    #[default]
    Unstarted,
    Planned,
    Swapped,
    Restarting,
    Restarted,
    Passed,
    GateFailed,
    RollbackRestarting,
    RollbackRestarted,
    RolledBack,
    RollbackFailed,
    SwapFailed,
    Skipped,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EntryProgress {
    pub phase: Phase,
    pub restart: Option<ProcessMark>,
    pub restart_after_restore: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ProcessMark {
    pub pid: Option<u32>,
    pub restarts: u32,
}

#[derive(Default)]
pub(crate) struct History {
    pub rollout: Option<Rollout>,
    pub progress: Vec<EntryProgress>,
    pub rollout_id: Option<String>,
    pub last: Option<Value>,
}

impl History {
    pub fn unfinished(&self) -> bool {
        self.rollout.is_some()
            && !self.progress.iter().any(|entry| {
                matches!(
                    entry.phase,
                    Phase::RolledBack | Phase::RollbackFailed | Phase::SwapFailed
                )
            })
            && self
                .progress
                .iter()
                .any(|entry| !matches!(entry.phase, Phase::Passed | Phase::Skipped))
    }

    fn record(&mut self, mut event: Value) -> io::Result<()> {
        if event["step"] == "started" {
            let rollout: Rollout =
                serde_json::from_value(event["rollout"].take()).map_err(io::Error::other)?;
            self.rollout_id = Some(
                event["run_id"]
                    .as_str()
                    .ok_or_else(|| invalid("journal is missing the rollout ID"))?
                    .to_owned(),
            );
            if !(1..=32).contains(&rollout.instances.len())
                || rollout.new_sha256.len() != 64
                || !rollout.new_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(invalid("invalid rollout in the journal"));
            }
            self.progress = vec![EntryProgress::default(); rollout.instances.len()];
            self.rollout = Some(rollout);
        } else if let (Some(rollout), false) = (&self.rollout, event["step"] == "interrupted") {
            let index = event["instance"]
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .and_then(|index| rollout.instances.get(index).map(|item| (index, item)))
                .filter(|(_, item)| {
                    event["app"] == item.app
                        && event["target"] == item.target.to_str().unwrap_or("")
                })
                .map(|(index, _)| index)
                .ok_or_else(|| invalid("journal entry does not match the rollout"))?;
            let progress = &mut self.progress[index];
            progress.phase = match event["step"].as_str() {
                Some("planned") => Phase::Planned,
                Some("swapped") => Phase::Swapped,
                Some("restarting") => Phase::Restarting,
                Some("restarted") => Phase::Restarted,
                Some("gated") if event["outcome"] == "pass" => Phase::Passed,
                Some("gated") if event["outcome"] == "fail" => Phase::GateFailed,
                Some("rollback_restarting") => Phase::RollbackRestarting,
                Some("rollback_restarted") => Phase::RollbackRestarted,
                Some("rolled_back") => Phase::RolledBack,
                Some("rollback_failed") => Phase::RollbackFailed,
                Some("swap_failed") => Phase::SwapFailed,
                Some("skipped") => Phase::Skipped,
                _ => return Err(invalid("unknown upgrade journal entry")),
            };
            if matches!(
                progress.phase,
                Phase::Restarting | Phase::RollbackRestarting
            ) {
                progress.restart = Some(
                    serde_json::from_value(event["before"].clone()).map_err(io::Error::other)?,
                );
            }
            if progress.phase == Phase::GateFailed {
                progress.restart_after_restore =
                    event["restart_after_restore"].as_bool().unwrap_or(true);
            }
            if let Some(reason) = event["reason"].as_str() {
                progress.reason = Some(reason.to_owned());
            }
        }
        self.last = Some(event);
        Ok(())
    }
}

impl Journal {
    pub fn open(state: &Path, name: &str) -> io::Result<Self> {
        let dir = state.join("runs-upgrade");
        ensure_private_dir(&dir)?;
        let dir = dir.join(name);
        ensure_private_dir(&dir)?;
        let file = open_file(&dir.join("journal.jsonl"), true)?;
        // An interrupted append may leave an unterminated suffix. Only the writer,
        // under the adapter lock, removes it before appending.
        let mut reader = BufReader::new(&file);
        let mut complete = 0;
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 {
            if !line.ends_with(b"\n") {
                file.set_len(complete)?;
                file.sync_all()?;
                break;
            }
            complete += line.len() as u64;
            line.clear();
        }
        File::open(dir)?.sync_all()?;
        Ok(Self { file })
    }

    pub fn append(&mut self, mut event: Value) -> io::Result<()> {
        event["at_ms"] = json!(now_ms());
        let mut line = serde_json::to_vec(&event).map_err(io::Error::other)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_all()
    }

    pub fn read(state: &Path, name: &str) -> io::Result<History> {
        let path = Self::path(state, name);
        for dir in [
            state.join("runs-upgrade"),
            state.join("runs-upgrade").join(name),
        ] {
            match check_private_dir(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(History::default())
                }
                Err(error) => return Err(error),
            }
        }
        let mut file = match open_file(&path, false) {
            Ok(file) => BufReader::new(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(History::default()),
            Err(error) => return Err(error),
        };
        let mut line = Vec::new();
        let mut history = History::default();
        while file.read_until(b'\n', &mut line)? > 0 {
            if !line.ends_with(b"\n") {
                break;
            }
            history.record(serde_json::from_slice(&line).map_err(io::Error::other)?)?;
            line.clear();
        }
        Ok(history)
    }

    pub fn path(state: &Path, name: &str) -> PathBuf {
        state.join("runs-upgrade").join(name).join("journal.jsonl")
    }
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => File::open(path.parent().expect("journal directory has a parent"))?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_private_dir(path)
}

fn check_private_dir(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid("journal directory must be private"));
    }
    Ok(())
}

fn open_file(path: &Path, append: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .append(append)
        .create(append)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid("journal must be a private regular file"));
    }
    Ok(file)
}
