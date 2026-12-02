use std::collections::BTreeMap;
use std::fs::File;
use std::io;

use oxidepm_adapter_ledger::files::{invalid, PrivateDir};
use oxidepm_adapter_ledger::journal::{hash, Journal, Record};
use rustix::fs::OFlags;
use rustix::process::{getrlimit, Resource};
use serde::{Deserialize, Serialize};

use super::roots::{lock, read_json, MANIFEST_LOCK};
use super::rows::{valid_hash, Row};

pub(super) const MAX_ROWS: usize = 20_000;
const LOG: &str = "manifest.jsonl";
const HEAD: &str = "manifest.head";
const MAX_LINE: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Op {
    Add,
    Update,
    Remove,
}

impl Op {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Update => "update",
            Self::Remove => "remove",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    sequence: u64,
    previous_sha256: Option<String>,
    op: Op,
    path: String,
    row: Row,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Head {
    pub records: u64,
    pub sha256: Option<String>,
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub head: Head,
    pub rows: BTreeMap<String, Row>,
}

impl Snapshot {
    fn apply(&mut self, record: Record<Entry>, line: &[u8]) -> io::Result<()> {
        let entry = record.entry;
        if Some(entry.sequence) != self.head.records.checked_add(1)
            || entry.previous_sha256 != self.head.sha256
        {
            return Err(invalid("record sequence or previous checksum mismatch"));
        }
        if entry.path != entry.row.path {
            return Err(invalid("record path does not match its row"));
        }
        entry.row.validate()?;
        let current = self.rows.get(&entry.path);
        match entry.op {
            Op::Add if current.is_none() => {
                if self.rows.len() == MAX_ROWS {
                    return Err(invalid(format!(
                        "the manifest holds at most {MAX_ROWS} rows"
                    )));
                }
                self.rows.insert(entry.path, entry.row);
            }
            Op::Update
                if current.is_some_and(|row| {
                    row.sha256 != entry.row.sha256 && row.created == entry.row.created
                }) =>
            {
                self.rows.insert(entry.path, entry.row);
            }
            Op::Remove if current == Some(&entry.row) => {
                self.rows.remove(&entry.path);
            }
            _ => return Err(invalid("operation does not match the current row")),
        }
        self.head.records = entry.sequence;
        self.head.sha256 = Some(hash(line));
        Ok(())
    }
}

pub(super) struct Manifest {
    dir: PrivateDir,
    _lock: File,
    write: bool,
    pub snapshot: Snapshot,
}

impl Manifest {
    pub fn open(dir: PrivateDir, write: bool) -> io::Result<Self> {
        let lock = lock(&dir, MANIFEST_LOCK, write, false)?
            .ok_or_else(|| invalid("manifest lock is missing"))?;
        let snapshot = replay(&dir, write)?;
        Ok(Self {
            dir,
            _lock: lock,
            write,
            snapshot,
        })
    }

    pub fn dir(&self) -> &PrivateDir {
        &self.dir
    }

    pub fn into_rows(self) -> BTreeMap<String, Row> {
        self.snapshot.rows
    }

    pub fn change(&mut self, op: Op, row: Row) -> io::Result<()> {
        let record = Record::new(Entry {
            sequence: self
                .snapshot
                .head
                .records
                .checked_add(1)
                .ok_or_else(|| invalid("manifest sequence exhausted"))?,
            previous_sha256: self.snapshot.head.sha256.clone(),
            op,
            path: row.path.clone(),
            row,
        })?;
        let line = record.line()?;
        if line.len() > MAX_LINE {
            return Err(invalid("manifest record exceeds 64 KiB"));
        }
        self.snapshot.apply(record, &line)?;
        if self.write {
            check_journal_capacity(&self.dir, line.len())?;
            let journal = journal(&self.dir);
            journal.stage_and_append(&line)?;
            save_head(&self.dir, &self.snapshot.head)?;
            journal.clear_stage()?;
        }
        Ok(())
    }
}

fn replay(dir: &PrivateDir, write: bool) -> io::Result<Snapshot> {
    let journal = journal(dir);
    let saved: Head = read_json(dir, HEAD, 1024)?.unwrap_or_default();
    match &saved.sha256 {
        None if saved.records == 0 => {}
        Some(hash) if saved.records > 0 && valid_hash(hash) => {}
        _ => return Err(invalid("invalid manifest checkpoint")),
    }
    let pending = if write { journal.pending_line()? } else { None };
    let mut snapshot = Snapshot::default();
    let suffix = journal.replay(pending.is_some(), |record, line| {
        snapshot.apply(record, line)?;
        let head = &snapshot.head;
        if head.records == saved.records && head.sha256 != saved.sha256 {
            return Err(invalid("checkpoint checksum mismatch"));
        }
        if head.records > saved.records
            && (head.records - saved.records != 1 || pending.as_deref() != Some(line))
        {
            return Err(invalid("record is beyond the saved head"));
        }
        Ok(())
    })?;
    if snapshot.head.records < saved.records {
        return Err(journal.bad_line(snapshot.head.records + 1, "record is missing"));
    }
    if !suffix.is_empty() && snapshot.head.records <= saved.records {
        return Err(journal.bad_line(snapshot.head.records, "committed record is incomplete"));
    }
    if snapshot.head.records > saved.records {
        check_journal_capacity(dir, suffix.len())?;
        journal.append(&suffix)?;
        save_head(dir, &snapshot.head)?;
    }
    if pending.is_some() {
        journal.clear_stage()?;
    }
    Ok(snapshot)
}

fn journal(dir: &PrivateDir) -> Journal<'_> {
    Journal::at(
        dir,
        "manifest.jsonl",
        "manifest.pending",
        "manifest",
        MAX_LINE,
    )
}

fn save_head(dir: &PrivateDir, head: &Head) -> io::Result<()> {
    dir.write_atomic(HEAD, &serde_json::to_vec(head)?)
}

fn check_journal_capacity(dir: &PrivateDir, additional: usize) -> io::Result<()> {
    let Some(limit) = getrlimit(Resource::Fsize)
        .current
        .filter(|_| additional != 0)
    else {
        return Ok(());
    };
    let length = match dir.file(LOG, OFlags::RDONLY)? {
        Some(file) => file.metadata()?.len(),
        None => 0,
    };
    if length.saturating_add(additional as u64) > limit {
        return Err(io::Error::other(format!(
            "appending would exceed the journal file size limit ({limit} bytes)"
        )));
    }
    Ok(())
}
