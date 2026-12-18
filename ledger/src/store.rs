//! Private ledger storage. The journal is replayed under a lock shared by all readers and writers.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use oxidepm_adapter_proto::messages::ActorView;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::decisions::Decisions;
use crate::deps::check_acyclic;
use crate::event_time::EventTimes;
use crate::evidence::{validate_move, Evidence, EvidenceLink};
use crate::files::{invalid, open_private, private_dir, write_atomic};
use crate::journal::{hash, Journal, MAX_LINE_BYTES, MAX_ROAD_LINE_BYTES};
use crate::lock::check_locked;
use crate::proposal::Proposal;
use crate::proposal_history::{ProposalHistory, ProposalRecord};
use crate::roads::RoadRecord;
use crate::row::check_id;
use crate::stage::StageSignOff;
use crate::stale::{is_stale, moved, now_ms, StaleRow, DEFAULT_STALE_AFTER_DAYS};
use crate::{percent, Row};

const SCHEMA_VERSION: u32 = 1;
const ROOT: &str = "ledgers";
const CURRENT: &str = "current.json";
const INITIAL_ROAD_FILE: &str = "1.json";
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
    SignOff,
    RoadNew,
    RoadUndo,
}

pub enum Change {
    Add(Row),
    Set(Row),
    Undo(String),
    UndoWithEvidence(String, EvidenceLink),
}

impl Change {
    fn parts(self) -> io::Result<(Operation, String, Option<Row>, Option<EvidenceLink>)> {
        Ok(match self {
            Self::Add(row) => {
                row.validate()?;
                (Operation::Add, row.id.clone(), Some(row), None)
            }
            Self::Set(row) => {
                row.validate()?;
                (Operation::Set, row.id.clone(), Some(row), None)
            }
            Self::Undo(id) => {
                check_id(&id)?;
                (Operation::Undo, id, None, None)
            }
            Self::UndoWithEvidence(id, evidence) => {
                check_id(&id)?;
                (Operation::Undo, id, None, Some(evidence))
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub row_id: String,
    pub before: Option<Row>,
    pub after: Option<Row>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<EvidenceLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_sign_off: Option<StageSignOff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub road: Option<RoadRecord>,
}

pub type Record = crate::journal::Record<Entry>;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Road {
    schema_version: u32,
    version: u32,
    finished_rows: u64,
}

/// Row-undo and stale-clock state saved when a road starts, restored when it is undone.
pub(crate) type RoadSaved = (BTreeMap<String, Vec<usize>>, BTreeMap<String, u64>);

#[derive(Debug)]
pub struct Ledger {
    pub(crate) name: String,
    pub snapshot: Snapshot,
    pub records: Vec<Record>,
    proposal_records: BTreeMap<u64, ProposalRecord>,
    pub(crate) initial_finished_rows: u64,
    pub(crate) event_times: Vec<Option<u64>>,
    pub(crate) active_changes: BTreeMap<String, Vec<usize>>,
    pub(crate) last_moves: BTreeMap<String, u64>,
    pub(crate) road_stack: Vec<RoadSaved>,
    pub(crate) road_jumps: Vec<usize>,
}

impl Ledger {
    fn new(name: &str, road: Road) -> Self {
        Self {
            name: name.into(),
            snapshot: Snapshot {
                schema_version: SCHEMA_VERSION,
                road_version: road.version,
                finished_rows: road.finished_rows,
                history_len: 0,
                history_sha256: None,
                rows: BTreeMap::new(),
            },
            records: Vec::new(),
            proposal_records: BTreeMap::new(),
            initial_finished_rows: road.finished_rows,
            event_times: Vec::new(),
            active_changes: BTreeMap::new(),
            last_moves: BTreeMap::new(),
            road_stack: Vec::new(),
            road_jumps: Vec::new(),
        }
    }

    pub fn stale_row(&self, name: &str, row: &Row, now: u64) -> Option<StaleRow> {
        let last_moved = *self.last_moves.get(&row.id)?;
        let days = row.stale_after_days.unwrap_or(DEFAULT_STALE_AFTER_DAYS);
        is_stale(now, last_moved, days).then(|| StaleRow {
            ledger: name.into(),
            id: row.id.clone(),
            last_moved,
            stale_after_days: days,
        })
    }

    fn undo_target(&self, id: &str) -> io::Result<&Option<Row>> {
        let index = self
            .active_changes
            .get(id)
            .and_then(|indices| indices.last())
            .ok_or_else(|| invalid(format!("row {id:?} has no change to undo")))?;
        Ok(&self.records[*index].entry.before)
    }

    pub(crate) fn next_sequence(&self) -> io::Result<u64> {
        self.snapshot
            .history_len
            .checked_add(1)
            .ok_or_else(|| invalid("history sequence exhausted"))
    }

    pub fn proposal_record(&self, sequence: u64) -> Option<&ProposalRecord> {
        self.proposal_records.get(&sequence)
    }

    pub(crate) fn applied_proposal(&self, id: &str) -> Option<(&Record, &ProposalRecord)> {
        let (&sequence, proposal) = self
            .proposal_records
            .iter()
            .find(|(_, record)| record.entry.approval_id == id)?;
        self.records
            .get((sequence - 1) as usize)
            .map(|record| (record, proposal))
    }

    pub(crate) fn row_record(
        &self,
        operation: Operation,
        row_id: String,
        before: Option<Row>,
        after: Option<Row>,
        evidence: Option<EvidenceLink>,
        at: u64,
    ) -> io::Result<Record> {
        Record::new(Entry {
            sequence: self.next_sequence()?,
            previous_sha256: self.snapshot.history_sha256.clone(),
            operation,
            row_id,
            moved_at: moved(before.as_ref(), after.as_ref()).then_some(at),
            before,
            after,
            evidence,
            stage_sign_off: None,
            road: None,
        })
    }

    pub(crate) fn apply(&mut self, record: Record, line: &[u8]) -> io::Result<()> {
        let entry = &record.entry;
        let max_line = match entry.operation {
            Operation::RoadNew | Operation::RoadUndo => MAX_ROAD_LINE_BYTES,
            _ => MAX_LINE_BYTES,
        };
        if line.len() > max_line {
            return Err(invalid("record too large"));
        }
        if Some(entry.sequence) != self.snapshot.history_len.checked_add(1)
            || entry.previous_sha256 != self.snapshot.history_sha256
        {
            return Err(invalid("record sequence or previous checksum mismatch"));
        }
        if entry.operation == Operation::SignOff {
            let sign_off = entry
                .stage_sign_off
                .as_ref()
                .filter(|_| {
                    entry.row_id.is_empty()
                        && entry.before.is_none()
                        && entry.after.is_none()
                        && entry.evidence.is_none()
                        && entry.moved_at.is_none()
                        && entry.road.is_none()
                })
                .ok_or_else(|| invalid("invalid stage history entry"))?;
            sign_off.validate()?;
        } else if matches!(entry.operation, Operation::RoadNew | Operation::RoadUndo) {
            self.apply_road(entry)?;
        } else {
            self.apply_row(entry)?;
        }
        self.snapshot.history_len = entry.sequence;
        self.snapshot.history_sha256 = Some(hash(line));
        self.records.push(record);
        Ok(())
    }

    fn apply_row(&mut self, entry: &Entry) -> io::Result<()> {
        if entry.stage_sign_off.is_some() {
            return Err(invalid("a row change cannot contain a stage sign-off"));
        }
        if entry.road.is_some() {
            return Err(invalid("a row change cannot contain a road record"));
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
            if entry.before.is_none() || moved(entry.before.as_ref(), Some(row)) {
                let time = entry.moved_at.or(row.last_moved).unwrap_or(row.updated_at);
                self.last_moves.insert(id.clone(), time);
            }
            self.snapshot.rows.insert(id.clone(), row.clone());
        } else {
            self.last_moves.remove(id);
            self.snapshot.rows.remove(id);
        }
        Ok(())
    }
}

pub struct Store {
    pub(crate) name: String,
    root: PathBuf,
    pub(crate) dir: PathBuf,
    time: Option<u64>,
}

impl Store {
    pub(crate) fn proposal_row(
        &self,
        snapshot: &Snapshot,
        proposal: &Proposal,
        actor: &ActorView,
        requester: &str,
    ) -> io::Result<Row> {
        let before = snapshot
            .rows
            .get(&proposal.row)
            .ok_or_else(|| invalid(format!("no row with ID {:?}", proposal.row)))?;
        check_locked(Some(before), Some(actor))?;
        let mut after = before.clone();
        proposal.movement.apply(&mut after);
        let mut links = proposal.links();
        self.verify_evidence(links.iter_mut())?;
        for link in links.into_iter().map(Evidence::Link) {
            if !after.evidence.contains(&link) {
                after.evidence.push(link);
            }
        }
        after.updated_by = requester.into();
        after.updated_at = self.now();
        if moved(Some(before), Some(&after)) {
            after.last_moved = Some(after.updated_at);
        }
        after.validate()?;
        check_acyclic(&snapshot.rows, Some(&after))?;
        validate_move(Some(before), Some(&after), false, None)?;
        Ok(after)
    }

    pub fn open(state: &Path, name: &str) -> io::Result<Self> {
        check_id(name)?;
        let root = state.join(ROOT);
        let dir = root.join(name);
        Ok(Self {
            name: name.into(),
            root,
            dir,
            time: None,
        })
    }

    /// Use a fixed event clock, in milliseconds since the Unix epoch.
    pub fn with_time(mut self, time: u64) -> Self {
        self.time = Some(time);
        self
    }

    pub(crate) fn now(&self) -> u64 {
        self.time.unwrap_or_else(now_ms)
    }

    pub(crate) fn names(state: &Path) -> io::Result<Vec<String>> {
        let root = state.join(ROOT);
        let mut names = Vec::new();
        if private_dir(&root, false)? {
            for entry in fs::read_dir(root)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if check_id(&name).is_ok() && entry.file_type()?.is_dir() {
                    names.push(name);
                }
            }
        }
        names.sort_unstable();
        Ok(names)
    }

    pub fn read(&self) -> io::Result<Ledger> {
        let Some(_lock) = self.lock(false, false)? else {
            return Ok(Ledger::new(&self.name, INITIAL_ROAD));
        };
        self.replay(false)
    }

    /// Read the ledger and decision histories, with their event times, under one shared lock.
    pub fn report_history(&self) -> io::Result<(Ledger, Decisions)> {
        let Some(_lock) = self.lock(false, false)? else {
            return Ok((Ledger::new(&self.name, INITIAL_ROAD), Decisions::default()));
        };
        let times = EventTimes::open(&self.dir)?;
        let ledger = self.replay_with_times(false, Some(&times))?;
        let decisions = self.replay_decisions_with_times(false, Some(&times))?;
        Ok((ledger, decisions))
    }

    /// Verify both journals under the same shared lock and return their record counts.
    pub fn verify(&self) -> io::Result<(u64, u64)> {
        let Some(_lock) = self.lock(false, false)? else {
            return Ok((0, 0));
        };
        let rows = self.replay(false)?.snapshot.history_len;
        let decisions = self.replay_decisions(false)?.record_count();
        Ok((rows, decisions))
    }

    /// Apply a change under an exclusive lock. A dry run validates the same operation under a
    /// shared lock and returns the proposed record without creating files. Locked rows require
    /// an attributed change through [Self::change_as].
    pub fn change(&self, change: Change, dry_run: bool) -> io::Result<Record> {
        self.change_inner(change, dry_run, None)
    }

    pub fn change_as(
        &self,
        change: Change,
        dry_run: bool,
        actor: &ActorView,
    ) -> io::Result<Record> {
        self.change_inner(change, dry_run, Some(actor))
    }

    fn change_inner(
        &self,
        change: Change,
        dry_run: bool,
        actor: Option<&ActorView>,
    ) -> io::Result<Record> {
        let (operation, row_id, mut after, mut evidence) = change.parts()?;
        check_locked(after.as_ref(), actor)?;
        let lock = self.lock(!dry_run && operation == Operation::Add, !dry_run)?;
        let mut ledger = match &lock {
            Some(_) => self.replay(!dry_run)?,
            None => Ledger::new(&self.name, INITIAL_ROAD),
        };
        let before = ledger.snapshot.rows.get(&row_id).cloned();
        check_locked(before.as_ref(), actor)?;
        match (operation, &before) {
            (Operation::Add, Some(_)) => {
                return Err(invalid(format!("row {row_id:?} already exists")))
            }
            (Operation::Set | Operation::Undo, None) => {
                return Err(invalid(format!("no row with ID {row_id:?}")));
            }
            _ => {}
        }
        if let (Operation::Add | Operation::Set, Some(row)) = (operation, &after) {
            check_acyclic(&ledger.snapshot.rows, Some(row))?;
        }
        self.verify_evidence(
            after
                .iter_mut()
                .flat_map(|row| row.evidence.iter_mut())
                .filter_map(|evidence| match evidence {
                    Evidence::Legacy(_) => None,
                    Evidence::Link(link) => Some(link),
                })
                .chain(evidence.iter_mut()),
        )?;
        if operation == Operation::Undo {
            after = ledger.undo_target(&row_id)?.clone();
            check_locked(after.as_ref(), actor)?;
        }
        validate_move(
            before.as_ref(),
            after.as_ref(),
            operation == Operation::Undo,
            evidence.as_ref(),
        )?;
        let at = self.now();
        let record = ledger.row_record(operation, row_id, before, after, evidence, at)?;
        if dry_run {
            ledger.apply(record.clone(), &record.line()?)?;
        } else {
            self.append(&mut ledger, &record, at)?;
        }
        Ok(record)
    }

    pub(crate) fn sign_off(
        &self,
        consume: impl FnOnce(&Snapshot) -> io::Result<StageSignOff>,
    ) -> io::Result<Record> {
        let _lock = self
            .lock(false, true)?
            .ok_or_else(|| invalid("the stage has no rows in this ledger"))?;
        let mut ledger = self.replay(true)?;
        let sequence = ledger.next_sequence()?;
        let sign_off = consume(&ledger.snapshot)?;
        let record = Record::new(Entry {
            sequence,
            previous_sha256: ledger.snapshot.history_sha256.clone(),
            operation: Operation::SignOff,
            row_id: String::new(),
            before: None,
            after: None,
            evidence: None,
            moved_at: None,
            stage_sign_off: Some(sign_off),
            road: None,
        })?;
        self.append(&mut ledger, &record, self.now())?;
        Ok(record)
    }

    pub(crate) fn append(&self, ledger: &mut Ledger, record: &Record, at: u64) -> io::Result<()> {
        let line = record.line()?;
        ledger.apply(record.clone(), &line)?;
        self.ensure_initial_road()?;
        EventTimes::write(
            &self.dir,
            ledger
                .snapshot
                .history_sha256
                .as_deref()
                .expect("appended record"),
            at,
        )?;
        let journal = self.journal();
        journal.stage_and_append(&line)?;
        write_atomic(&self.dir, CURRENT, &serde_json::to_vec(&ledger.snapshot)?)?;
        journal.clear_stage()
    }

    pub(crate) fn lock(&self, create: bool, exclusive: bool) -> io::Result<Option<File>> {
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

    fn journal(&self) -> Journal<'_> {
        Journal::path(&self.dir, "history.jsonl", "history.pending", "history")
            .with_max_line_bytes(MAX_ROAD_LINE_BYTES)
    }

    pub(crate) fn replay(&self, recover: bool) -> io::Result<Ledger> {
        self.replay_with_times(recover, None)
    }

    fn replay_with_times(&self, recover: bool, times: Option<&EventTimes>) -> io::Result<Ledger> {
        let road = self.road()?;
        let mut ledger = Ledger::new(&self.name, road.unwrap_or(INITIAL_ROAD));
        let journal = self.journal();
        let proposals = ProposalHistory::open(&self.dir)?;
        let mut approval_ids = HashSet::new();
        let suffix = journal.replay(recover, |record, line| {
            ledger.apply(record, line)?;
            let digest = ledger
                .snapshot
                .history_sha256
                .as_deref()
                .expect("replayed record");
            let row = ledger.records.last().expect("replayed record");
            if let Some(proposal) = proposals.get(digest, row)? {
                if !approval_ids.insert(proposal.entry.approval_id.clone()) {
                    return Err(invalid("duplicate approval ID in proposal history"));
                }
                ledger.proposal_records.insert(row.entry.sequence, proposal);
            }
            if let Some(times) = times {
                ledger.event_times.push(times.get(digest)?);
            }
            Ok(())
        })?;
        if !ledger.records.is_empty() && road.is_none() {
            return Err(invalid("initial road is missing"));
        }
        self.check_snapshot(&ledger)?;
        journal.append(&suffix)?;
        Ok(ledger)
    }

    fn check_snapshot(&self, ledger: &Ledger) -> io::Result<()> {
        let Some(saved) = read_json::<Snapshot>(&self.dir.join(CURRENT))? else {
            return Ok(());
        };
        let current = &ledger.snapshot;
        if saved.schema_version != SCHEMA_VERSION {
            return Err(invalid("unsupported snapshot version"));
        }
        if saved.history_len > current.history_len {
            return Err(self
                .journal()
                .bad_line(ledger.records.len() + 1, "record missing from history"));
        }
        if saved.history_len == current.history_len {
            if saved.history_sha256 != current.history_sha256 {
                return Err(self
                    .journal()
                    .bad_line(ledger.records.len(), "snapshot checksum mismatch"));
            }
            if saved != *current {
                return Err(invalid("current.json does not match history"));
            }
        } else if saved.history_len != 0 {
            let at = saved.history_len as usize - 1;
            let digest = ledger.records[at + 1].entry.previous_sha256.as_ref();
            if saved.history_sha256.as_ref() != digest {
                return Err(self
                    .journal()
                    .bad_line(at + 1, "snapshot checksum mismatch"));
            }
        }
        Ok(())
    }
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    open_private(path, OpenOptions::new().read(true))?
        .map(|file| serde_json::from_reader(BufReader::new(file)).map_err(io::Error::from))
        .transpose()
}
