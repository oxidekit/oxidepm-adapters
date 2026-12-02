//! Project verified ledger history into a bounded public report.

mod markdown;
pub use markdown::markdown;

use std::collections::BTreeMap;
use std::io;

use serde::Serialize;

use crate::decisions::{Decisions, ReportDecisionKind};
use crate::evidence::{Evidence, EvidenceLink};
use crate::export::{public_evidence, PublicEvidence};
use crate::report_inputs::{self, Artifacts, Input, Inputs, Questions, Sentinel};
use crate::stale::{moved, StaleRow, DAY_MS};
use crate::{percent, Entry, Ledger, Operation, Row, RowState};

pub const HOUR_MS: u64 = 3_600_000;

pub fn parse_since(value: &str) -> io::Result<u64> {
    let duration = value
        .strip_suffix('h')
        .map(|n| (n, HOUR_MS))
        .or_else(|| value.strip_suffix('d').map(|n| (n, DAY_MS)))
        .filter(|(n, _)| n.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|(n, unit)| n.parse::<u64>().ok()?.checked_mul(unit))
        .filter(|duration| (HOUR_MS..=30 * DAY_MS).contains(duration));
    duration.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "--since requires a duration from 1h to 30d",
        )
    })
}

#[derive(Serialize)]
pub struct Report<'a> {
    road: Road,
    moved_rows: Items<Move<'a>>,
    stage_closes: Items<StageClose>,
    decisions: Items<DecisionChange>,
    stale_rows: Items<StaleRow>,
    sentinel: &'a Input<Sentinel>,
    artifacts: &'a Input<Artifacts>,
    questions: &'a Input<Questions>,
    generated_at: u64,
    window: Window,
}

#[derive(Serialize)]
struct Window {
    since: u64,
    until: u64,
    duration_ms: u64,
    last_move: LastMove,
    unplaced_events: usize,
}

#[derive(Default, Serialize)]
#[serde(tag = "status", content = "at", rename_all = "snake_case")]
enum LastMove {
    #[default]
    None,
    Unknown,
    Known(u64),
}

#[derive(Serialize)]
struct Road {
    percent_now: u8,
    percent_at_start: Option<u8>,
    opening_unknown: Option<String>,
    changes: Items<RoadChange>,
}

#[derive(Serialize)]
struct RoadChange {
    at: Option<u64>,
    from_version: u32,
    to_version: u32,
    before_percent: u8,
    after_percent: u8,
    reason: String,
}

#[derive(Serialize)]
struct Move<'a> {
    at: Option<u64>,
    id: &'a str,
    before: Option<Progress>,
    after: Option<Progress>,
    evidence: Items<PublicEvidence<'a>>,
}

#[derive(Clone, PartialEq, Serialize)]
struct Progress {
    steps: u8,
    state: RowState,
}

impl From<&Row> for Progress {
    fn from(row: &Row) -> Self {
        Self {
            steps: row.steps,
            state: row.state,
        }
    }
}

#[derive(Serialize)]
struct StageClose {
    stage: String,
    at: Option<u64>,
}

#[derive(Serialize)]
struct DecisionChange {
    at: Option<u64>,
    number: u64,
    change: ReportDecisionKind,
    text: String,
}

#[derive(Serialize)]
struct Items<T> {
    items: Vec<T>,
    more: usize,
}

impl<T> Default for Items<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            more: 0,
        }
    }
}

impl<T> Items<T> {
    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn push(&mut self, item: T, limit: usize) {
        if self.items.len() < limit {
            self.items.push(item);
        } else {
            self.more += 1;
        }
    }
}

/// Project the histories returned by [crate::Store::report_history].
pub fn build_report<'a>(
    ledger: &'a Ledger,
    decisions: &Decisions,
    inputs: &'a Inputs,
    since_ms: u64,
    now: u64,
) -> Report<'a> {
    let since = now.saturating_sub(since_ms);
    let mut report = Report {
        road: Road {
            percent_now: ledger.snapshot.percent(),
            percent_at_start: None,
            opening_unknown: None,
            changes: Items::default(),
        },
        moved_rows: Items::default(),
        stage_closes: Items::default(),
        decisions: Items::default(),
        stale_rows: Items::default(),
        sentinel: &inputs.sentinel,
        artifacts: &inputs.artifacts,
        questions: &inputs.questions,
        generated_at: now,
        window: Window {
            since,
            until: now,
            duration_ms: since_ms,
            last_move: LastMove::None,
            unplaced_events: 0,
        },
    };
    let mut opening = Opening::default();
    let ledger_times: Vec<_> = ledger
        .records
        .iter()
        .enumerate()
        .map(|(index, record)| {
            ledger
                .event_times
                .get(index)
                .copied()
                .flatten()
                .or(record.entry.moved_at)
        })
        .collect();
    for (index, (record, when)) in ledger
        .records
        .iter()
        .zip(placements(&ledger_times, since, now))
        .enumerate()
    {
        let entry = &record.entry;
        opening.observe(index, entry, when.start);
        let has_move =
            entry.road.is_some() || row_moved(entry.before.as_ref(), entry.after.as_ref());
        if has_move && when.window != Position::After {
            report.window.last_move = when.at.map_or(LastMove::Unknown, LastMove::Known);
        }
        match when.window {
            Position::Within => report.add_entry(entry, when.at),
            Position::Uncertain if has_move || entry.stage_sign_off.is_some() => {
                report.window.unplaced_events += 1;
            }
            _ => {}
        }
    }
    match opening.percent(ledger) {
        Ok(percent) => report.road.percent_at_start = Some(percent),
        Err(reason) => report.road.opening_unknown = Some(reason),
    }

    let decision_times: Vec<_> = decisions
        .report_events
        .iter()
        .map(|event| event.at)
        .collect();
    for (event, when) in decisions
        .report_events
        .iter()
        .zip(placements(&decision_times, since, now))
    {
        match when.window {
            Position::Within => {
                let decision = decisions.get(event.n).expect("decision was replayed");
                report.decisions.push(
                    DecisionChange {
                        at: when.at,
                        number: event.n,
                        change: event.kind,
                        text: report_inputs::text(decision.text, 200),
                    },
                    40,
                );
            }
            Position::Uncertain => report.window.unplaced_events += 1,
            _ => {}
        }
    }

    for row in ledger.snapshot.rows.values() {
        if let Some(stale) = ledger.stale_row(&ledger.name, row, now) {
            report.stale_rows.push(stale, 50);
        }
    }
    report
}

impl<'a> Report<'a> {
    fn add_entry(&mut self, entry: &'a Entry, at: Option<u64>) {
        if let Some(road) = &entry.road {
            self.road.changes.push(
                RoadChange {
                    at,
                    from_version: road.from_version,
                    to_version: road.to_version,
                    before_percent: road.before_percent,
                    after_percent: road.after_percent,
                    reason: report_inputs::text(&road.reason, 1024),
                },
                20,
            );
            let undo = entry.operation == Operation::RoadUndo;
            for after in &road.rows {
                let before = road
                    .archived_rows
                    .binary_search_by(|row| row.id.cmp(&after.id))
                    .ok()
                    .map(|index| &road.archived_rows[index]);
                if (!undo || before.is_some()) && row_moved(before, Some(after)) {
                    self.add_move(&after.id, before, Some(after), at, None, undo);
                }
            }
        } else if let Some(sign_off) = &entry.stage_sign_off {
            self.stage_closes.push(
                StageClose {
                    stage: report_inputs::text(&sign_off.stage, 160),
                    at,
                },
                30,
            );
        } else if row_moved(entry.before.as_ref(), entry.after.as_ref()) {
            self.add_move(
                &entry.row_id,
                entry.before.as_ref(),
                entry.after.as_ref(),
                at,
                entry.evidence.as_ref(),
                entry.operation == Operation::Undo,
            );
        }
    }

    fn add_move(
        &mut self,
        id: &'a str,
        before: Option<&'a Row>,
        after: Option<&'a Row>,
        at: Option<u64>,
        undo_link: Option<&'a EvidenceLink>,
        undo: bool,
    ) {
        if self.moved_rows.items.len() == 50 {
            self.moved_rows.more += 1;
            return;
        }
        let mut evidence = Items::default();
        if undo {
            if let Some(link) = undo_link {
                evidence.push(public_evidence(link), 4);
            }
        } else {
            let added = after
                .into_iter()
                .flat_map(|row| &row.evidence)
                .filter(|value| !before.is_some_and(|old| old.evidence.contains(value)));
            for value in added {
                if let Evidence::Link(link) = value {
                    evidence.push(public_evidence(link), 4);
                }
            }
        }
        self.moved_rows.push(
            Move {
                at,
                id,
                before: before.map(Progress::from),
                after: after.map(Progress::from),
                evidence,
            },
            50,
        );
    }
}

fn row_moved(before: Option<&Row>, after: Option<&Row>) -> bool {
    if let (Some(before), Some(after)) = (before, after) {
        return moved(Some(before), Some(after));
    }
    before
        .or(after)
        .is_some_and(|row| row.steps != 0 || row.state != RowState::Open)
}

#[derive(Clone, Copy, PartialEq)]
enum Start {
    Before,
    AtOrAfter,
    Uncertain,
}

#[derive(Clone, Copy, PartialEq)]
enum Position {
    Before,
    Within,
    After,
    Uncertain,
}

struct Placement {
    start: Start,
    window: Position,
    at: Option<u64>,
}

fn placements(times: &[Option<u64>], since: u64, now: u64) -> impl Iterator<Item = Placement> + '_ {
    let mut lower = None;
    let mut dated = times.iter().copied().flatten().peekable();
    times.iter().map(move |&at| {
        if let Some(at) = at {
            lower = dated.next();
            return placement(Some(at), Some(at), since, now, Some(at));
        }
        let upper = dated
            .peek()
            .copied()
            .or_else(|| lower.is_none_or(|lower| lower <= now).then_some(now));
        let bounds_ordered = lower.zip(upper).is_none_or(|(lower, upper)| lower <= upper);
        if bounds_ordered {
            placement(lower, upper, since, now, None)
        } else {
            placement(None, None, since, now, None)
        }
    })
}

fn placement(
    lower: Option<u64>,
    upper: Option<u64>,
    since: u64,
    now: u64,
    at: Option<u64>,
) -> Placement {
    let (start, window) = if upper.is_some_and(|upper| upper < since) {
        (Start::Before, Position::Before)
    } else if since == 0 || lower.is_some_and(|lower| lower >= since) {
        let position = if lower.is_some_and(|lower| lower > now) {
            Position::After
        } else if upper.is_some_and(|upper| upper <= now) {
            Position::Within
        } else {
            Position::Uncertain
        };
        (Start::AtOrAfter, position)
    } else {
        (Start::Uncertain, Position::Uncertain)
    };
    Placement { start, window, at }
}

#[derive(Default)]
struct Opening {
    end: usize,
    uncertain: usize,
    reached_start: bool,
    out_of_order: bool,
}

impl Opening {
    fn observe(&mut self, index: usize, entry: &Entry, start: Start) {
        if !affects_percent(entry) {
            return;
        }
        match start {
            Start::Before => {
                self.end = index + 1;
                self.out_of_order |= self.reached_start;
            }
            Start::AtOrAfter => self.reached_start = true,
            Start::Uncertain => self.uncertain += 1,
        }
    }

    fn percent(&self, ledger: &Ledger) -> Result<u8, String> {
        if self.out_of_order {
            return Err("event timestamps are out of order around the start of the window".into());
        }
        if self.uncertain > 0 {
            return Err(format!(
                "{} progress {} without an event timestamp could be on either side of the start of the window",
                self.uncertain,
                if self.uncertain == 1 { "change" } else { "changes" },
            ));
        }
        let mut finished = ledger.initial_finished_rows;
        let mut rows: BTreeMap<&str, &Row> = BTreeMap::new();
        for record in &ledger.records[..self.end] {
            let entry = &record.entry;
            if let Some(road) = &entry.road {
                finished = road.finished_after;
                rows = road.rows.iter().map(|row| (row.id.as_str(), row)).collect();
            } else if let Some(after) = &entry.after {
                rows.insert(&entry.row_id, after);
            } else {
                rows.remove(entry.row_id.as_str());
            }
        }
        Ok(percent(finished, rows.into_values()))
    }
}

fn affects_percent(entry: &Entry) -> bool {
    entry.road.is_some()
        || entry.before.as_ref().map(Row::progress) != entry.after.as_ref().map(Row::progress)
}
