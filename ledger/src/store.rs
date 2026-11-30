//! Private ledger storage. The journal is replayed under a lock shared by all readers and writers.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::files::{invalid, open_private, private_dir, remove_if_present, sync_dir, write_atomic};
use crate::row::{check_id, MAX_ROW_BYTES};
use crate::{percent, Row};

const SCHEMA_VERSION: u32 = 1;
const CURRENT: &str = "current.json";
const HISTORY: &str = "history.jsonl";
const PENDING: &str = "history.pending";
const INITIAL_ROAD_FILE: &str = "1.json";
const MAX_LINE_BYTES: usize = 2 * MAX_ROW_BYTES + 1024;
const INITIAL_ROAD: Road = Road {
    schema_version: SCHEMA_VERSION,
    version: 1,
    finished_rows: 0,
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub schema_version: u32,
    pub road_version: u32,
    pub finished_rows: u64,
    pub history_len: u64,
    pub history_sha256: Option<String>,
    pub rows: BTreeMap<String, Row>,
}

impl Snapshot {
    pub fn percent(&self) -> u8 {
        percent(self.finished_rows, self.rows.values())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Add,
    Set,
    Undo,
}

pub enum Change {
    Add(Row),
    Set(Row),
    Undo(String),
}

impl Change {
    fn parts(self) -> io::Result<(Operation, String, Option<Row>)> {
        Ok(match self {
            Self::Add(row) => {
                row.validate()?;
                (Operation::Add, row.id.clone(), Some(row))
            }
            Self::Set(row) => {
                row.validate()?;
                (Operation::Set, row.id.clone(), Some(row))
            }
            Self::Undo(id) => {
                check_id(&id)?;
                (Operation::Undo, id, None)
            }
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub sequence: u64,
    pub previous_sha256: Option<String>,
    pub operation: Operation,
    pub row_id: String,
    pub before: Option<Row>,
    pub after: Option<Row>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub entry: Entry,
    pub sha256: String,
}

impl Record {
    fn new(entry: Entry) -> io::Result<Self> {
        let sha256 = hash(&serde_json::to_vec(&entry)?);
        Ok(Self { entry, sha256 })
    }

    fn line(&self) -> io::Result<Vec<u8>> {
        let mut line = serde_json::to_vec(self)?;
        line.push(b'\n');
        Ok(line)
    }

    fn decode(line: &[u8]) -> io::Result<Self> {
        let record: Self = serde_json::from_slice(line)?;
        if record.line()? != line || record.sha256 != hash(&serde_json::to_vec(&record.entry)?) {
            return Err(invalid("record checksum or encoding mismatch"));
        }
        Ok(record)
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Road {
    schema_version: u32,
    version: u32,
    finished_rows: u64,
}

#[derive(Debug)]
pub struct Ledger {
    pub snapshot: Snapshot,
    pub records: Vec<Record>,
    active_changes: BTreeMap<String, Vec<usize>>,
}

impl Ledger {
    fn new(road: Road) -> Self {
        Self {
            snapshot: Snapshot {
                schema_version: SCHEMA_VERSION,
                road_version: road.version,
                finished_rows: road.finished_rows,
                history_len: 0,
                history_sha256: None,
                rows: BTreeMap::new(),
            },
            records: Vec::new(),
            active_changes: BTreeMap::new(),
        }
    }

    fn undo_target(&self, id: &str) -> io::Result<&Option<Row>> {
        let index = self
            .active_changes
            .get(id)
            .and_then(|indices| indices.last())
            .ok_or_else(|| invalid(format!("row {id:?} has no change to undo")))?;
        Ok(&self.records[*index].entry.before)
    }

    fn apply(&mut self, record: Record, line: &[u8]) -> io::Result<()> {
        let entry = &record.entry;
        if Some(entry.sequence) != self.snapshot.history_len.checked_add(1)
            || entry.previous_sha256 != self.snapshot.history_sha256
        {
            return Err(invalid("record sequence or previous checksum mismatch"));
        }
        let id = &entry.row_id;
        if self.snapshot.rows.get(id) != entry.before.as_ref() {
            return Err(invalid("previous row state mismatch"));
        }
        if let Some(row) = &entry.after {
            row.validate()?;
            if row.id != *id {
                return Err(invalid("row ID mismatch"));
            }
        }
        match (entry.operation, &entry.before, &entry.after) {
            (Operation::Add, None, Some(_)) | (Operation::Set, Some(_), Some(_)) => self
                .active_changes
                .entry(id.clone())
                .or_default()
                .push(self.records.len()),
            (Operation::Undo, Some(_), after) if self.undo_target(id)? == after => {
                self.active_changes
                    .get_mut(id)
                    .expect("undo target exists")
                    .pop();
            }
            _ => return Err(invalid("invalid row operation")),
        }
        if let Some(row) = &entry.after {
            self.snapshot.rows.insert(id.clone(), row.clone());
        } else {
            self.snapshot.rows.remove(id);
        }
        self.snapshot.history_len = entry.sequence;
        self.snapshot.history_sha256 = Some(hash(line));
        self.records.push(record);
        Ok(())
    }
}

pub struct Store {
    root: PathBuf,
    dir: PathBuf,
}

impl Store {
    pub fn open(state: &Path, name: &str) -> io::Result<Self> {
        check_id(name)?;
        let root = state.join("ledgers");
        let dir = root.join(name);
        Ok(Self { root, dir })
    }

    pub fn read(&self) -> io::Result<Ledger> {
        let Some(_lock) = self.lock(false, false)? else {
            return Ok(Ledger::new(INITIAL_ROAD));
        };
        self.replay(false)
    }

    /// Apply a change under an exclusive lock. A dry run validates the same operation under a
    /// shared lock and returns the proposed record without creating files.
    pub fn change(&self, change: Change, dry_run: bool) -> io::Result<Record> {
        let (operation, row_id, mut after) = change.parts()?;
        let lock = self.lock(!dry_run && operation == Operation::Add, !dry_run)?;
        let mut ledger = match &lock {
            Some(_) => self.replay(!dry_run)?,
            None => Ledger::new(INITIAL_ROAD),
        };
        let before = ledger.snapshot.rows.get(&row_id).cloned();
        match (operation, &before) {
            (Operation::Add, Some(_)) => {
                return Err(invalid(format!("row {row_id:?} already exists")))
            }
            (Operation::Set | Operation::Undo, None) => {
                return Err(invalid(format!("no row with ID {row_id:?}")));
            }
            (Operation::Undo, Some(_)) => after = ledger.undo_target(&row_id)?.clone(),
            _ => {}
        }
        let record = Record::new(Entry {
            sequence: ledger
                .snapshot
                .history_len
                .checked_add(1)
                .ok_or_else(|| invalid("history sequence exhausted"))?,
            previous_sha256: ledger.snapshot.history_sha256.clone(),
            operation,
            row_id,
            before,
            after,
        })?;
        let line = record.line()?;
        ledger.apply(record.clone(), &line)?;
        if !dry_run {
            self.ensure_initial_road()?;
            write_atomic(&self.dir, PENDING, &line)?;
            self.append(&line)?;
            write_atomic(&self.dir, CURRENT, &serde_json::to_vec(&ledger.snapshot)?)?;
            remove_if_present(&self.dir.join(PENDING))?;
        }
        Ok(record)
    }

    fn lock(&self, create: bool, exclusive: bool) -> io::Result<Option<File>> {
        if !private_dir(&self.root, create)? || !private_dir(&self.dir, create)? {
            return Ok(None);
        }
        let Some(file) = open_private(
            &self.dir.join("ledger.lock"),
            OpenOptions::new()
                .read(true)
                .write(exclusive)
                .create(create),
        )?
        else {
            return Ok(None);
        };
        if exclusive {
            file.lock()?;
        } else {
            file.lock_shared()?;
        }
        Ok(Some(file))
    }

    fn road(&self) -> io::Result<Option<Road>> {
        let dir = self.dir.join("roads");
        if !private_dir(&dir, false)? {
            return Ok(None);
        }
        let road: Option<Road> = read_json(&dir.join(INITIAL_ROAD_FILE))?;
        if road.is_some_and(|road| road.schema_version != SCHEMA_VERSION || road.version != 1) {
            return Err(invalid("unsupported road version"));
        }
        Ok(road)
    }

    fn ensure_initial_road(&self) -> io::Result<()> {
        if self.road()?.is_none() {
            let dir = self.dir.join("roads");
            private_dir(&dir, true)?;
            write_atomic(&dir, INITIAL_ROAD_FILE, &serde_json::to_vec(&INITIAL_ROAD)?)?;
        }
        Ok(())
    }

    fn replay(&self, recover: bool) -> io::Result<Ledger> {
        let road = self.road()?;
        let mut ledger = Ledger::new(road.unwrap_or(INITIAL_ROAD));
        let mut suffix = Vec::new();
        if let Some(file) = open_private(&self.dir.join(HISTORY), OpenOptions::new().read(true))? {
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            loop {
                line.clear();
                if reader
                    .by_ref()
                    .take((MAX_LINE_BYTES + 1) as u64)
                    .read_until(b'\n', &mut line)?
                    == 0
                {
                    break;
                }
                let number = ledger.records.len() + 1;
                if line.len() > MAX_LINE_BYTES {
                    return Err(bad_line(number, "record too large"));
                }
                if !line.ends_with(b"\n") {
                    let pending = self
                        .pending(&line, recover)?
                        .ok_or_else(|| bad_line(number, "incomplete record"))?;
                    suffix.extend_from_slice(&pending[line.len()..]);
                    line = pending;
                }
                let record = Record::decode(&line).map_err(|error| bad_line(number, error))?;
                ledger
                    .apply(record, &line)
                    .map_err(|error| bad_line(number, error))?;
            }
        }
        if !ledger.records.is_empty() && road.is_none() {
            return Err(invalid("initial road is missing"));
        }
        self.check_snapshot(&ledger)?;
        if !suffix.is_empty() {
            self.append(&suffix)?;
        }
        Ok(ledger)
    }

    fn pending(&self, prefix: &[u8], recover: bool) -> io::Result<Option<Vec<u8>>> {
        if !recover {
            return Ok(None);
        }
        let Some(file) = open_private(&self.dir.join(PENDING), OpenOptions::new().read(true))?
        else {
            return Ok(None);
        };
        let mut pending = Vec::new();
        file.take((MAX_LINE_BYTES + 1) as u64)
            .read_to_end(&mut pending)?;
        Ok((pending.len() <= MAX_LINE_BYTES
            && pending.ends_with(b"\n")
            && pending.starts_with(prefix))
        .then_some(pending))
    }

    fn check_snapshot(&self, ledger: &Ledger) -> io::Result<()> {
        let Some(saved) = read_json::<Snapshot>(&self.dir.join(CURRENT))? else {
            return Ok(());
        };
        let current = &ledger.snapshot;
        if saved.schema_version != SCHEMA_VERSION || saved.road_version != current.road_version {
            return Err(invalid("unsupported snapshot version"));
        }
        if saved.history_len > current.history_len {
            return Err(bad_line(
                ledger.records.len() + 1,
                "record missing from history",
            ));
        }
        if saved.history_len == current.history_len {
            if saved.history_sha256 != current.history_sha256 {
                return Err(bad_line(ledger.records.len(), "snapshot checksum mismatch"));
            }
            if saved != *current {
                return Err(invalid("current.json does not match history"));
            }
        } else if saved.history_len != 0 {
            let at = saved.history_len as usize - 1;
            let digest = ledger.records[at + 1].entry.previous_sha256.as_ref();
            if saved.history_sha256.as_ref() != digest {
                return Err(bad_line(at + 1, "snapshot checksum mismatch"));
            }
        }
        Ok(())
    }

    fn append(&self, bytes: &[u8]) -> io::Result<()> {
        let mut file = open_private(
            &self.dir.join(HISTORY),
            OpenOptions::new().append(true).create(true),
        )?
        .ok_or_else(|| invalid("ledger directory was removed"))?;
        file.write_all(bytes)?;
        file.sync_data()?;
        sync_dir(&self.dir)
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    open_private(path, OpenOptions::new().read(true))?
        .map(|file| serde_json::from_reader(BufReader::new(file)).map_err(io::Error::from))
        .transpose()
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn bad_line(number: usize, detail: impl std::fmt::Display) -> io::Error {
    invalid(format!("history line {number}: {detail}"))
}
