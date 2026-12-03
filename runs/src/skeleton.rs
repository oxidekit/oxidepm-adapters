//! The skeleton every verb of the adapter follows: preflight, run with caps, judge, roll back,
//! over one run record. One run of a campaign name is active at a time.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::caps::{Caps, Ended};
use crate::files::{open_private, private_dir};
use crate::record::{new_run_id, Identity, Record, State, Store};

/// A campaign name: lower-case letters, digits, `-` and `_`, up to 64.
pub fn valid_campaign(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Holds the right to run a campaign. The lock is released when this is dropped or the process
/// ends, so a stopped adapter never leaves a campaign blocked.
pub struct CampaignLock {
    file: File,
}

impl Drop for CampaignLock {
    fn drop(&mut self) {
        // A concurrent spawn can briefly share the descriptor until its exec closes it.
        let _ = self.file.unlock();
    }
}

pub fn lock_campaign(store: &Store, campaign: &str) -> io::Result<Option<CampaignLock>> {
    let dir: PathBuf = store.dir().join("locks");
    private_dir(&dir)?;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    let file = open_private(&dir.join(campaign), &mut opts)?;
    // SAFETY: flock on a descriptor this function owns.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(CampaignLock { file }));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(None)
    } else {
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn campaign_unlocks_when_the_guard_ends_with_a_shared_descriptor() {
        let state = tempfile::tempdir().unwrap();
        let store = Store::open(state.path()).unwrap();
        let lock = lock_campaign(&store, "checks.step").unwrap().unwrap();
        let _inherited = lock.file.try_clone().unwrap();
        assert!(lock_campaign(&store, "checks.step").unwrap().is_none());
        drop(lock);
        assert!(lock_campaign(&store, "checks.step").unwrap().is_some());
    }
}

/// What a run produced, as the judge sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub ended: Ended,
    pub detail: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail(String),
}

/// What a verb supplies. Each phase gets the run's identity (caps, hashes, ids).
pub trait Phases {
    /// Check everything before anything starts. An error refuses the run.
    fn preflight(&mut self, run: &Identity) -> Result<(), String>;
    /// Do the work under the run's caps.
    fn run(&mut self, run: &Identity) -> io::Result<Outcome>;
    /// Decide whether the outcome is good.
    fn judge(&mut self, run: &Identity, outcome: &Outcome) -> Verdict;
    /// Attach evidence before the final record, including for capped and aborted runs.
    fn record_evidence(&mut self, _run: &Identity, _outcome: &mut Outcome) -> io::Result<()> {
        Ok(())
    }
    /// Undo what a failed or capped run changed, inside the verb's own work directory. Returns
    /// whether anything was rolled back.
    fn rollback(&mut self, _run: &Identity, _why: &str) -> io::Result<bool> {
        Ok(false)
    }
}

/// How a run was asked for.
pub struct Request {
    pub verb: String,
    pub campaign: String,
    pub scope_hash: String,
    pub source_id: Option<String>,
    pub tree_hash: Option<String>,
    pub caps: Caps,
}

#[derive(Debug)]
pub enum RunError {
    /// Another run of the campaign is active. The refusal is recorded.
    Busy(Box<Record>),
    Io(io::Error),
}

impl From<io::Error> for RunError {
    fn from(error: io::Error) -> Self {
        RunError::Io(error)
    }
}

/// Run a verb through the skeleton. Every step that changes the state is appended to the
/// record. Returns the last record of the run.
pub fn execute(
    store: &Store,
    request: Request,
    phases: &mut impl Phases,
) -> Result<Record, RunError> {
    let run = Identity {
        run_id: new_run_id(),
        verb: request.verb,
        campaign: request.campaign,
        scope_hash: request.scope_hash,
        source_id: request.source_id,
        tree_hash: request.tree_hash,
        caps: request.caps,
    };
    let Some(_lock) = lock_campaign(store, &run.campaign)? else {
        let record = store.append(
            &run,
            State::Refused,
            json!({"reason": "another run of this campaign is active"}),
        )?;
        return Err(RunError::Busy(Box::new(record)));
    };
    store.append(&run, State::Preflight, Value::Null)?;
    if let Err(reason) = phases.preflight(&run) {
        return Ok(store.append(&run, State::Refused, json!({"reason": reason}))?);
    }
    store.append(&run, State::Running, Value::Null)?;
    let mut outcome = match phases.run(&run) {
        Ok(outcome) => outcome,
        Err(error) => {
            let why = format!("could not run: {error}");
            let detail = json!({"reason": why});
            return Ok(finish(store, &run, phases, State::Failed, &why, detail)?);
        }
    };
    let (mut state, mut why) = match outcome.ended {
        Ended::Capped(kind) => (State::Capped, format!("{} cap reached", kind.name())),
        Ended::Aborted => (State::Aborted, "the adapter was stopping".to_string()),
        _ => {
            store.append(&run, State::Judging, Value::Null)?;
            match phases.judge(&run, &outcome) {
                Verdict::Pass => (State::Passed, String::new()),
                Verdict::Fail(why) => (State::Failed, why),
            }
        }
    };
    if let Err(error) = phases.record_evidence(&run, &mut outcome) {
        outcome.detail["evidence_error"] = json!(error.to_string());
        if state == State::Passed {
            state = State::Failed;
            why = "could not write run evidence".into();
        }
    }
    let mut detail = outcome.detail;
    if !why.is_empty() && detail["reason"].is_null() {
        detail["reason"] = json!(why);
    }
    if matches!(state, State::Passed) {
        return Ok(store.append(&run, state, detail)?);
    }
    Ok(finish(store, &run, phases, state, &why, detail)?)
}

/// End a run that did not pass: roll back, then record how it ended. A run that was rolled back
/// ends as `rolled_back` and keeps the state it came from in its detail.
fn finish(
    store: &Store,
    run: &Identity,
    phases: &mut impl Phases,
    state: State,
    why: &str,
    mut detail: Value,
) -> io::Result<Record> {
    if state == State::Aborted {
        return store.append(run, state, detail);
    }
    store.append(run, State::RollingBack, json!({"after": state}))?;
    match phases.rollback(run, why) {
        Ok(true) => {
            detail["rolled_back_from"] = json!(state);
            store.append(run, State::RolledBack, detail)
        }
        Ok(false) => store.append(run, state, detail),
        Err(error) => {
            detail["rollback_error"] = json!(error.to_string());
            store.append(run, state, detail)
        }
    }
}
