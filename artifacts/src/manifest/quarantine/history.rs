use std::collections::BTreeMap;
use std::io;

use oxidepm_adapter_ledger::files::{invalid, PrivateDir};
use oxidepm_adapter_ledger::journal::{hash, Journal, Record};
use serde::{Deserialize, Serialize};

use super::super::plan::{check_path, valid_id};
use super::super::roots::read_json;
use super::super::rows::Row;
use super::super::store::{check_file_capacity, Manifest, Op, MAX_ROWS};
use super::files::Expected;

const LOG: &str = "quarantine.jsonl";
const STAGED: &str = "quarantine.pending";
pub const INTENT: &str = "quarantine.intent";
const MAX_LINE: usize = 8 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Custody {
    pub plan_id: String,
    pub dev: u64,
    pub ino: u64,
    pub moved_at: u64,
    pub row: Row,
}

impl Custody {
    pub fn expected(&self) -> Expected<'_> {
        Expected {
            dev: self.dev,
            ino: self.ino,
            size: self.row.size,
            sha256: &self.row.sha256,
            mtime: None,
        }
    }

    fn validate(&self) -> io::Result<()> {
        if !valid_id(&self.plan_id) {
            return Err(invalid("invalid quarantine plan id"));
        }
        check_path(&self.row.path)?;
        self.row.validate()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Move,
    Restore,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub action: Action,
    pub file: Custody,
}

impl Transition {
    pub fn intent(dir: &PrivateDir) -> io::Result<Option<Self>> {
        let intent: Option<Self> = read_json(dir, INTENT, MAX_LINE)?;
        if let Some(intent) = &intent {
            intent.file.validate()?;
        }
        Ok(intent)
    }

    pub fn stage(&self, dir: &PrivateDir) -> io::Result<()> {
        dir.write_atomic(INTENT, &serde_json::to_vec(self)?)
    }

    pub fn clear(dir: &PrivateDir) -> io::Result<()> {
        dir.remove_if_present(INTENT)?;
        dir.sync()
    }

    fn manifest_op(&self) -> (Op, Option<String>) {
        match self.action {
            Action::Move => (
                Op::Remove,
                Some(format!("quarantined {}", self.file.plan_id)),
            ),
            Action::Restore => (Op::Add, None),
        }
    }

    pub fn check_capacity(&self, manifest: &Manifest, history: &History) -> io::Result<()> {
        let (op, note) = self.manifest_op();
        if op == Op::Add && manifest.snapshot.rows.len() == MAX_ROWS {
            return Err(invalid(format!(
                "the manifest holds at most {MAX_ROWS} rows"
            )));
        }
        manifest.check_change_capacity(op, self.file.row.clone(), note)?;
        let line = history.line(self.clone())?;
        check_file_capacity(manifest.dir(), LOG, line.len())
    }

    pub fn finish(self, manifest: &mut Manifest, history: &mut History) -> io::Result<()> {
        let (op, note) = self.manifest_op();
        let current = manifest.snapshot.rows.get(&self.file.row.path);
        match (op, current) {
            (Op::Remove, None) => {}
            (Op::Add, Some(row)) if row == &self.file.row => {}
            (Op::Remove, Some(row)) if row == &self.file.row => {
                manifest.record_change(op, self.file.row.clone(), note)?;
            }
            (Op::Add, None) => manifest.record_change(op, self.file.row.clone(), note)?,
            _ => return Err(invalid("manifest row differs from the quarantine record")),
        }
        if history.last.as_ref() != Some(&self) {
            history.append(manifest.dir(), self)?;
        }
        Self::clear(manifest.dir())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    sequence: u64,
    previous_sha256: Option<String>,
    transition: Transition,
}

#[derive(Default)]
pub struct History {
    pub files: BTreeMap<String, BTreeMap<String, Custody>>,
    sequence: u64,
    sha256: Option<String>,
    last: Option<Transition>,
}

impl History {
    pub fn read(dir: &PrivateDir, recover: bool) -> io::Result<Self> {
        let journal = journal(dir);
        let mut history = Self::default();
        let suffix = journal.replay(recover, |record, line| history.apply(record, line))?;
        if recover {
            check_file_capacity(dir, LOG, suffix.len())?;
            journal.append(&suffix)?;
            if journal.pending_line()?.is_some() {
                journal.clear_stage()?;
            }
        }
        Ok(history)
    }

    fn record(&self, transition: Transition) -> io::Result<Record<Entry>> {
        Record::new(Entry {
            sequence: self
                .sequence
                .checked_add(1)
                .ok_or_else(|| invalid("quarantine history is full"))?,
            previous_sha256: self.sha256.clone(),
            transition,
        })
    }

    fn line(&self, transition: Transition) -> io::Result<Vec<u8>> {
        let line = self.record(transition)?.line()?;
        if line.len() > MAX_LINE {
            return Err(invalid("quarantine record is too large"));
        }
        Ok(line)
    }

    fn append(&mut self, dir: &PrivateDir, transition: Transition) -> io::Result<()> {
        let record = self.record(transition)?;
        let line = record.line()?;
        check_file_capacity(dir, LOG, line.len())?;
        self.apply(record, &line)?;
        let journal = journal(dir);
        journal.stage_and_append(&line)?;
        journal.clear_stage()
    }

    fn apply(&mut self, record: Record<Entry>, line: &[u8]) -> io::Result<()> {
        let entry = record.entry;
        if Some(entry.sequence) != self.sequence.checked_add(1)
            || entry.previous_sha256 != self.sha256
        {
            return Err(invalid(
                "quarantine record sequence or previous checksum mismatch",
            ));
        }
        let file = &entry.transition.file;
        file.validate()?;
        let files = self.files.entry(file.plan_id.clone()).or_default();
        let previous = files.get(&file.row.path);
        match entry.transition.action {
            Action::Move if previous.is_none() => {
                files.insert(file.row.path.clone(), file.clone());
            }
            Action::Restore if previous == Some(file) => {
                files.remove(&file.row.path);
                if files.is_empty() {
                    self.files.remove(&file.plan_id);
                }
            }
            _ => {
                return Err(invalid(
                    "quarantine operation does not match the file history",
                ))
            }
        }
        self.sequence = entry.sequence;
        self.sha256 = Some(hash(line));
        self.last = Some(entry.transition);
        Ok(())
    }
}

fn journal(dir: &PrivateDir) -> Journal<'_> {
    Journal::at(dir, LOG, STAGED, "quarantine history", MAX_LINE)
}
