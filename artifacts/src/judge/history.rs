use std::fs::File;
use std::io;
use std::path::Path;

use oxidepm_adapter_ledger::files::{invalid, PrivateDir};
use oxidepm_adapter_ledger::journal::{Journal, Record};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

use crate::manifest::{check_file_capacity, lock, read_json, rows::valid_hash};

use super::{ProofClass, Reason, TestCounts, Verdict};

const LOG: &str = "judgements.jsonl";
const HEAD: &str = "judgements.head";
const PENDING: &str = "judgements.pending";
const LOCK: &str = "judgements.lock";
const MAX_LINE: usize = 4096;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub sequence: u64,
    pub previous_sha256: Option<String>,
    pub suite: Option<String>,
    pub result_sha256: Option<String>,
    pub rules_sha256: Option<String>,
    pub verdict: Verdict,
    pub reasons: Vec<Reason>,
    pub proof_class: Option<ProofClass>,
    pub tests: Option<Counts>,
    pub at: u64,
}

impl Entry {
    fn validate(&self) -> io::Result<()> {
        if let Some(suite) = &self.suite {
            super::token(suite, "suite", 64)?;
        }
        if [&self.result_sha256, &self.rules_sha256]
            .into_iter()
            .flatten()
            .any(|digest| !valid_hash(digest))
        {
            return Err(invalid("invalid input checksum"));
        }
        if self
            .proof_class
            .is_some_and(|class| class > ProofClass::Container)
        {
            return Err(invalid("human proof class in judgement"));
        }
        let valid = match self.verdict {
            Verdict::Pass => {
                self.reasons.is_empty()
                    && self.suite.is_some()
                    && self.result_sha256.is_some()
                    && self.rules_sha256.is_some()
                    && self.proof_class.is_some()
                    && self.tests.as_ref().is_some_and(|counts| counts.total > 0)
            }
            Verdict::Fail | Verdict::Inconclusive => matches!(
                self.reasons.as_slice(),
                [reason] if reason.text == reason.code.text()
            ),
        };
        if !valid {
            return Err(invalid("invalid judgement"));
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Counts {
    pub total: u64,
    pub passed: u64,
    pub failed: u64,
}

impl From<&TestCounts> for Counts {
    fn from(counts: &TestCounts) -> Self {
        Self {
            total: counts.total,
            passed: counts.passed,
            failed: counts.failed,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    sequence: u64,
    sha256: Option<String>,
}

impl Head {
    fn save(&self, dir: &PrivateDir) -> io::Result<()> {
        dir.write_atomic(HEAD, &serde_json::to_vec(self)?)
    }
}

struct LockedDir {
    dir: PrivateDir,
    _lock: File,
}

pub(super) struct History {
    directory: Option<LockedDir>,
    head: Head,
    pub last_pass: Option<u64>,
}

impl History {
    pub fn open(
        state: &Path,
        write: bool,
        baseline_suite: Option<&str>,
        mut observe: impl FnMut(&Record<Entry>) -> io::Result<()>,
    ) -> io::Result<Self> {
        let directory = lock_history(state, write)?;
        let mut head = Head::default();
        let mut last_pass = None;
        if let Some(locked) = &directory {
            let dir = &locked.dir;
            let journal = journal(dir);
            let saved: Head = read_json(dir, HEAD, MAX_LINE)?.unwrap_or_default();
            match &saved.sha256 {
                None if saved.sequence == 0 => {}
                Some(digest) if saved.sequence != 0 && valid_hash(digest) => {}
                _ => return Err(invalid("invalid judgement checkpoint")),
            }
            let pending = if write { journal.pending_line()? } else { None };
            let suffix = journal.replay(pending.is_some(), |record: Record<Entry>, line| {
                let entry = &record.entry;
                if Some(entry.sequence) != head.sequence.checked_add(1)
                    || entry.previous_sha256 != head.sha256
                {
                    return Err(invalid("record sequence or previous checksum mismatch"));
                }
                entry.validate()?;
                if entry.sequence == saved.sequence && saved.sha256.as_ref() != Some(&record.sha256)
                {
                    return Err(invalid("checkpoint checksum mismatch"));
                }
                if entry.sequence > saved.sequence
                    && (entry.sequence - saved.sequence != 1 || pending.as_deref() != Some(line))
                {
                    return Err(invalid("record is beyond the saved head"));
                }
                if entry.verdict == Verdict::Pass && entry.suite.as_deref() == baseline_suite {
                    last_pass = entry.tests.as_ref().map(|counts| counts.total);
                }
                observe(&record)?;
                head = Head {
                    sequence: entry.sequence,
                    sha256: Some(record.sha256),
                };
                Ok(())
            })?;
            if head.sequence < saved.sequence {
                return Err(journal.bad_line(head.sequence + 1, "record is missing"));
            }
            if !suffix.is_empty() && head.sequence <= saved.sequence {
                return Err(journal.bad_line(head.sequence, "committed record is incomplete"));
            }
            if head.sequence > saved.sequence {
                check_file_capacity(dir, LOG, suffix.len())?;
                journal.append(&suffix)?;
                head.save(dir)?;
            }
            if pending.is_some() {
                journal.clear_stage()?;
            }
        }
        Ok(Self {
            directory,
            head,
            last_pass,
        })
    }

    pub fn head(&self) -> (u64, Option<&str>) {
        (self.head.sequence, self.head.sha256.as_deref())
    }

    pub fn append(
        &self,
        entry: impl FnOnce(u64, Option<String>) -> Entry,
    ) -> io::Result<Record<Entry>> {
        let dir = &self
            .directory
            .as_ref()
            .ok_or_else(|| invalid("judgement directory is missing"))?
            .dir;
        let sequence = self
            .head
            .sequence
            .checked_add(1)
            .ok_or_else(|| invalid("judgement sequence exhausted"))?;
        let entry = entry(sequence, self.head.sha256.clone());
        entry.validate()?;
        let record = Record::new(entry)?;
        let line = record.line()?;
        if line.len() > MAX_LINE {
            return Err(invalid("judgement record is too large"));
        }
        check_file_capacity(dir, LOG, line.len())?;
        let journal = journal(dir);
        journal.stage_and_append(&line)?;
        Head {
            sequence,
            sha256: Some(record.sha256.clone()),
        }
        .save(dir)?;
        journal.clear_stage()?;
        Ok(record)
    }
}

fn lock_history(state: &Path, write: bool) -> io::Result<Option<LockedDir>> {
    let Some(dir) = PrivateDir::open(state)?.child("judge", write)? else {
        return Ok(None);
    };
    let guard = match lock(&dir, LOCK, write, write)? {
        Some(guard) => guard,
        None => {
            let mut has_state = false;
            for name in [LOG, HEAD, PENDING] {
                has_state |= dir.file(name, OFlags::RDONLY)?.is_some();
            }
            if !has_state {
                return Ok(None);
            }
            // A first writer may have created the lock since the first open.
            lock(&dir, LOCK, false, false)?.ok_or_else(|| invalid("judgement lock is missing"))?
        }
    };
    Ok(Some(LockedDir { dir, _lock: guard }))
}

fn journal(dir: &PrivateDir) -> Journal<'_> {
    Journal::at(dir, LOG, PENDING, "judgement history", MAX_LINE)
}
