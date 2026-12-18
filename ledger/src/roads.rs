//! Road versions. A new road archives the current rows, folds finished rows into the
//! completed count and records the percentage before and after with a reason.

use std::collections::BTreeSet;
use std::io;

use oxidepm_adapter_proto::messages::ActorView;
use serde::{Deserialize, Serialize};

use crate::deps::find_cycle;
use crate::evidence::{validate_move, Evidence};
use crate::files::invalid;
use crate::lock::is_human;
use crate::stale::moved;
use crate::store::{Entry, Ledger, Operation, Record};
use crate::{percent, Row, RowState, Store};

const MAX_REASON_BYTES: usize = 1024;
const UNDO_REASON: &str = "Undo of road creation";

/// The request to start a new road. `rows` replaces the open rows of the old road when
/// given; otherwise the open rows carry over unchanged. Finished rows are folded away.
#[derive(Clone, Debug, Default)]
pub struct RoadRequest {
    pub reason: String,
    pub rows: Option<Vec<Row>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoadRecord {
    pub from_version: u32,
    pub to_version: u32,
    pub before_percent: u8,
    pub after_percent: u8,
    pub reason: String,
    pub approved_by: String,
    pub finished_before: u64,
    pub finished_after: u64,
    /// The rows of the road that ended, in ID order.
    pub archived_rows: Vec<Row>,
    /// The rows of the road that starts, in ID order.
    pub rows: Vec<Row>,
    /// For an undo, the sequence of the road record it reverses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undoes: Option<u64>,
}

/// A percentage jump between roads, as shown by `show`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RoadJump {
    pub sequence: u64,
    pub road_version: u32,
    pub before_percent: u8,
    pub after_percent: u8,
    pub reason: String,
    pub approved_by: String,
}

impl Ledger {
    pub(crate) fn latest_road_entry(&self) -> Option<&Entry> {
        Some(&self.records[*self.road_jumps.last()?].entry)
    }

    /// The most recent road creation that is still in effect.
    pub fn road_jump(&self) -> Option<RoadJump> {
        let entry = self.latest_road_entry()?;
        let road = entry.road.as_ref()?;
        Some(RoadJump {
            sequence: entry.sequence,
            road_version: road.to_version,
            before_percent: road.before_percent,
            after_percent: road.after_percent,
            reason: road.reason.clone(),
            approved_by: road.approved_by.clone(),
        })
    }

    pub(crate) fn apply_road(&mut self, entry: &Entry) -> io::Result<()> {
        let road = entry
            .road
            .as_ref()
            .filter(|_| {
                entry.row_id.is_empty()
                    && entry.before.is_none()
                    && entry.after.is_none()
                    && entry.evidence.is_none()
                    && entry.stage_sign_off.is_none()
            })
            .ok_or_else(|| invalid("invalid road history entry"))?;
        road.validate()?;
        let snapshot = &self.snapshot;
        if road.from_version != snapshot.road_version
            || road.finished_before != snapshot.finished_rows
            || road.before_percent != snapshot.percent()
            || !road.archived_rows.iter().eq(snapshot.rows.values())
        {
            return Err(invalid("road record does not match the current road"));
        }
        let mut last_moves = self.last_moves.clone();
        match entry.operation {
            Operation::RoadNew => {
                let moved_at = entry
                    .moved_at
                    .ok_or_else(|| invalid("road record has no timestamp"))?;
                let folded = road
                    .archived_rows
                    .iter()
                    .filter(|row| row.state == RowState::Done)
                    .count() as u64;
                if road.undoes.is_some()
                    || road.to_version != road.from_version.checked_add(1).unwrap_or(0)
                    || Some(road.finished_after) != road.finished_before.checked_add(folded)
                    || road.rows.iter().any(|row| row.state == RowState::Done)
                {
                    return Err(invalid("invalid road creation"));
                }
                last_moves.retain(|id, _| {
                    road.rows.iter().any(|row| {
                        &row.id == id
                            && road
                                .archived_rows
                                .iter()
                                .find(|old| old.id == row.id)
                                .is_some_and(|old| !moved(Some(old), Some(row)))
                    })
                });
                for row in &road.rows {
                    last_moves
                        .entry(row.id.clone())
                        .or_insert_with(|| row.last_moved.unwrap_or(moved_at));
                }
                self.road_stack.push((
                    std::mem::take(&mut self.active_changes),
                    std::mem::replace(&mut self.last_moves, last_moves),
                ));
                self.road_jumps.push(self.records.len());
            }
            _ => {
                let target = self
                    .records
                    .last()
                    .filter(|_| road.undoes == Some(self.snapshot.history_len))
                    .filter(|record| record.entry.operation == Operation::RoadNew)
                    .and_then(|record| record.entry.road.as_ref())
                    .ok_or_else(|| {
                        invalid("only the latest road creation can be undone, and only once")
                    })?;
                if road.from_version != target.to_version
                    || road.to_version != target.from_version
                    || road.before_percent != target.after_percent
                    || road.after_percent != target.before_percent
                    || road.finished_before != target.finished_after
                    || road.finished_after != target.finished_before
                    || road.rows != target.archived_rows
                    || road.archived_rows != target.rows
                {
                    return Err(invalid("road undo does not reverse the road creation"));
                }
                let (changes, moves) = self
                    .road_stack
                    .pop()
                    .ok_or_else(|| invalid("no road to undo"))?;
                self.road_jumps.pop();
                self.active_changes = changes;
                self.last_moves = moves;
            }
        }
        self.snapshot.road_version = road.to_version;
        self.snapshot.finished_rows = road.finished_after;
        self.snapshot.rows = road
            .rows
            .iter()
            .map(|row| (row.id.clone(), row.clone()))
            .collect();
        Ok(())
    }
}

impl RoadRecord {
    fn validate(&self) -> io::Result<()> {
        let reason = self.reason.trim();
        if reason.is_empty() || self.reason.len() > MAX_REASON_BYTES {
            return Err(invalid("a road needs a reason of 1 to 1024 bytes"));
        }
        if !valid_approver(&self.approved_by)
            || self.before_percent > 100
            || self.after_percent > 100
        {
            return Err(invalid("invalid road record"));
        }
        let mut previous: Option<&str> = None;
        for row in &self.rows {
            row.validate()?;
            if previous.is_some_and(|id| id >= row.id.as_str()) {
                return Err(invalid("road rows must be unique and in ID order"));
            }
            previous = Some(&row.id);
        }
        if self.after_percent != percent(self.finished_after, &self.rows) {
            return Err(invalid("road percentage does not match its rows"));
        }
        let graph = self
            .rows
            .iter()
            .map(|row| (row.id.as_str(), &row.depends_on))
            .collect();
        find_cycle(&graph)
    }
}

fn valid_approver(approver: &str) -> bool {
    approver.strip_prefix("human:").is_some_and(|label| {
        (1..=32).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    })
}

fn approver(actor: &ActorView) -> io::Result<String> {
    if !is_human(Some(actor)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "only a human actor may start or undo a road",
        ));
    }
    let approved_by = format!("human:{}", actor.label);
    if !valid_approver(&approved_by) {
        return Err(invalid("the approver label is not valid for a road record"));
    }
    Ok(approved_by)
}

impl Store {
    /// Start a new road. A dry run validates under a shared lock without writing.
    pub fn road_new(
        &self,
        mut request: RoadRequest,
        dry_run: bool,
        actor: &ActorView,
    ) -> io::Result<Record> {
        let approved_by = approver(actor)?;
        request.reason = request.reason.trim().to_owned();
        if request.reason.is_empty() {
            return Err(invalid("a new road requires a reason"));
        }
        let lock = self.lock(false, !dry_run)?;
        let mut ledger = lock
            .as_ref()
            .map(|_| self.replay(!dry_run))
            .transpose()?
            .ok_or_else(|| invalid("the ledger has no rows to start a road from"))?;
        let snapshot = &ledger.snapshot;
        let archived_rows: Vec<Row> = snapshot.rows.values().cloned().collect();
        let folded: BTreeSet<&str> = archived_rows
            .iter()
            .filter(|row| row.state == RowState::Done)
            .map(|row| row.id.as_str())
            .collect();
        let mut rows = match request.rows.take() {
            Some(rows) => rows,
            None => archived_rows
                .iter()
                .filter(|row| row.state != RowState::Done)
                .cloned()
                .collect(),
        };
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        let ids: BTreeSet<String> = rows.iter().map(|row| row.id.clone()).collect();
        for row in &mut rows {
            row.validate()?;
            if row.state == RowState::Done {
                return Err(invalid("a new road starts with no finished rows"));
            }
            let mut kept = Vec::new();
            for dependency in std::mem::take(&mut row.depends_on) {
                if ids.contains(&dependency) {
                    kept.push(dependency);
                } else if !folded.contains(dependency.as_str()) {
                    return Err(invalid(format!(
                        "row {:?} depends on unknown row {dependency:?}",
                        row.id
                    )));
                }
            }
            row.depends_on = kept;
        }
        self.verify_evidence(rows.iter_mut().flat_map(|row| {
            row.evidence
                .iter_mut()
                .filter_map(|evidence| match evidence {
                    Evidence::Legacy(_) => None,
                    Evidence::Link(link) => Some(link),
                })
        }))?;
        for row in &rows {
            let carried = archived_rows.iter().find(|old| old.id == row.id);
            if carried != Some(row) {
                validate_move(carried, Some(row), false, None)?;
            }
        }
        let finished_before = snapshot.finished_rows;
        let finished_after = finished_before + folded.len() as u64;
        let road = RoadRecord {
            from_version: snapshot.road_version,
            to_version: snapshot
                .road_version
                .checked_add(1)
                .ok_or_else(|| invalid("road version exhausted"))?,
            before_percent: snapshot.percent(),
            after_percent: percent(finished_after, &rows),
            reason: request.reason,
            approved_by,
            finished_before,
            finished_after,
            archived_rows,
            rows,
            undoes: None,
        };
        self.append_road(&mut ledger, Operation::RoadNew, road, dry_run)
    }

    /// Undo the latest road creation, restoring the previous road. It must be the last
    /// record in the history, so nothing changed on the new road is lost.
    pub fn road_undo(&self, dry_run: bool, actor: &ActorView) -> io::Result<Record> {
        let approved_by = approver(actor)?;
        let lock = self.lock(false, !dry_run)?;
        let mut ledger = lock
            .as_ref()
            .map(|_| self.replay(!dry_run))
            .transpose()?
            .ok_or_else(|| invalid("the ledger has no road to undo"))?;
        let record = ledger
            .records
            .last()
            .filter(|record| record.entry.operation == Operation::RoadNew)
            .ok_or_else(|| invalid("only the latest road creation can be undone, and only once"))?;
        let target = record.entry.road.as_ref().expect("validated road record");
        let road = RoadRecord {
            from_version: target.to_version,
            to_version: target.from_version,
            before_percent: target.after_percent,
            after_percent: target.before_percent,
            reason: UNDO_REASON.into(),
            approved_by,
            finished_before: target.finished_after,
            finished_after: target.finished_before,
            archived_rows: target.rows.clone(),
            rows: target.archived_rows.clone(),
            undoes: Some(record.entry.sequence),
        };
        self.append_road(&mut ledger, Operation::RoadUndo, road, dry_run)
    }

    fn append_road(
        &self,
        ledger: &mut Ledger,
        operation: Operation,
        road: RoadRecord,
        dry_run: bool,
    ) -> io::Result<Record> {
        let at = self.now();
        let record = Record::new(Entry {
            sequence: ledger.next_sequence()?,
            previous_sha256: ledger.snapshot.history_sha256.clone(),
            operation,
            row_id: String::new(),
            before: None,
            after: None,
            evidence: None,
            moved_at: (operation == Operation::RoadNew).then_some(at),
            stage_sign_off: None,
            road: Some(road),
        })?;
        if dry_run {
            ledger.apply(record.clone(), &record.line()?)?;
        } else {
            self.append(ledger, &record, at)?;
        }
        Ok(record)
    }
}
