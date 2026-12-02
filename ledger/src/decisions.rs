//! Numbered decisions and their append-only supersession records.

use std::collections::BTreeMap;
use std::io;

use serde::{Deserialize, Serialize};

use crate::event_time::EventTimes;
use crate::files::{invalid, write_atomic};
use crate::journal::{hash, Journal, Record};
use crate::store::{read_json, Store};

const CHECKPOINT: &str = "decisions.head.json";
const MAX_DECISION_BYTES: usize = 16 * 1024;
const REMOVED_LINK: &str = "removed: ";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    Active,
    Superseded,
    Removed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub n: u64,
    pub date: Option<String>,
    pub text: String,
    pub status: DecisionStatus,
    pub links: Vec<String>,
}

impl Decision {
    fn validate(&self) -> io::Result<()> {
        if self.n == 0 || self.text.trim().is_empty() {
            return Err(input_error("decisions need a positive number and text"));
        }
        if self
            .date
            .as_ref()
            .is_some_and(|date| date.trim().is_empty())
            || self.links.iter().any(|link| link.trim().is_empty())
        {
            return Err(input_error("decision date and links must not be blank"));
        }
        if self.status == DecisionStatus::Removed {
            let mut terms = removed_terms(&self.links).peekable();
            if terms.peek().is_none() || terms.any(|term| !term.chars().any(char::is_alphanumeric))
            {
                return Err(input_error(
                    "removed decisions need a word, phrase or ID to check",
                ));
            }
        }
        if serde_json::to_vec(self)?.len() > MAX_DECISION_BYTES {
            return Err(input_error("encoded decision exceeds 16 KiB"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct DecisionView<'a> {
    pub n: u64,
    pub date: Option<&'a str>,
    pub text: &'a str,
    pub status: DecisionStatus,
    pub links: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub successor: Option<u64>,
}

pub(super) fn removed_terms(links: &[String]) -> impl Iterator<Item = &str> {
    links
        .iter()
        .filter_map(|link| link.strip_prefix(REMOVED_LINK))
}

struct StoredDecision {
    original: Decision,
    successor: Option<u64>,
}

impl StoredDecision {
    fn view(&self) -> DecisionView<'_> {
        let decision = &self.original;
        DecisionView {
            n: decision.n,
            date: decision.date.as_deref(),
            text: &decision.text,
            status: if self.successor.is_some() {
                DecisionStatus::Superseded
            } else {
                decision.status
            },
            links: &decision.links,
            successor: self.successor,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "operation", deny_unknown_fields)]
enum Event {
    Add { decision: Decision },
    Supersede { n: u64, successor: u64 },
}

impl Event {
    fn report_event(&self) -> (u64, ReportDecisionKind) {
        match self {
            Self::Add { decision } => (decision.n, ReportDecisionKind::Added),
            Self::Supersede { n, .. } => (*n, ReportDecisionKind::Superseded),
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReportDecisionKind {
    Added,
    Superseded,
}

pub(crate) struct ReportDecisionEvent {
    pub(crate) n: u64,
    pub(crate) kind: ReportDecisionKind,
    pub(crate) at: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    sequence: u64,
    previous_sha256: Option<String>,
    event: Event,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Head {
    sequence: u64,
    sha256: Option<String>,
}

#[derive(Default)]
pub struct Decisions {
    entries: BTreeMap<u64, StoredDecision>,
    head: Head,
    pub(crate) report_events: Vec<ReportDecisionEvent>,
}

impl Decisions {
    pub fn get(&self, n: u64) -> Option<DecisionView<'_>> {
        self.entries.get(&n).map(StoredDecision::view)
    }

    pub fn iter(&self) -> impl Iterator<Item = DecisionView<'_>> {
        self.entries.values().map(StoredDecision::view)
    }

    pub(crate) fn original(&self, n: u64) -> Option<&Decision> {
        self.entries.get(&n).map(|stored| &stored.original)
    }

    pub(crate) fn record_count(&self) -> u64 {
        self.head.sequence
    }

    fn apply(&mut self, record: Record<Entry>, line: &[u8]) -> io::Result<()> {
        let entry = record.entry;
        if Some(entry.sequence) != self.head.sequence.checked_add(1)
            || entry.previous_sha256 != self.head.sha256
        {
            return Err(invalid("record sequence or previous checksum mismatch"));
        }
        match entry.event {
            Event::Add { decision } => {
                decision.validate()?;
                if self.entries.contains_key(&decision.n) {
                    return Err(input_error(format!(
                        "decision {} already exists",
                        decision.n
                    )));
                }
                self.entries.insert(
                    decision.n,
                    StoredDecision {
                        original: decision,
                        successor: None,
                    },
                );
            }
            Event::Supersede { n, successor } => {
                if n == successor {
                    return Err(input_error("a decision cannot supersede itself"));
                }
                let successor_view = self.get(successor).ok_or_else(|| no_decision(successor))?;
                if successor_view.status == DecisionStatus::Superseded {
                    return Err(input_error(format!(
                        "successor {successor} is already superseded"
                    )));
                }
                let decision = self.entries.get_mut(&n).ok_or_else(|| no_decision(n))?;
                if decision.view().status == DecisionStatus::Superseded {
                    return Err(input_error(format!("decision {n} is already superseded")));
                }
                decision.successor = Some(successor);
            }
        }
        self.head = Head {
            sequence: entry.sequence,
            sha256: Some(hash(line)),
        };
        Ok(())
    }
}

impl Store {
    pub fn read_decisions(&self) -> io::Result<Decisions> {
        let Some(_lock) = self.lock(false, false)? else {
            return Ok(Decisions::default());
        };
        self.replay_decisions(false)
    }

    pub fn add_decision(
        &self,
        date: String,
        text: String,
        mut links: Vec<String>,
        terms: Vec<String>,
        dry_run: bool,
    ) -> io::Result<Decision> {
        let status = if terms.is_empty() {
            DecisionStatus::Active
        } else {
            DecisionStatus::Removed
        };
        links.extend(
            terms
                .iter()
                .map(|term| format!("{REMOVED_LINK}{}", term.trim())),
        );
        let mut decision = Decision {
            n: 1,
            date: Some(date),
            text,
            status,
            links,
        };
        decision.validate()?;

        let _lock = self.lock(!dry_run, !dry_run)?;
        let mut decisions = self.replay_decisions(!dry_run)?;
        let last = decisions.entries.last_key_value().map_or(0, |(n, _)| *n);
        let n = last
            .checked_add(1)
            .ok_or_else(|| input_error("decision numbers exhausted"))?;
        decision.n = n;
        self.record_decision(
            &mut decisions,
            Event::Add {
                decision: decision.clone(),
            },
            dry_run,
        )?;
        Ok(decision)
    }

    pub fn supersede_decision(&self, n: u64, successor: u64, dry_run: bool) -> io::Result<()> {
        let Some(_lock) = self.lock(false, !dry_run)? else {
            return Err(no_decision(n));
        };
        let mut decisions = self.replay_decisions(!dry_run)?;
        self.record_decision(&mut decisions, Event::Supersede { n, successor }, dry_run)
    }

    pub fn import_decisions(&self, text: &str, dry_run: bool) -> io::Result<usize> {
        let proposals = parse_markdown(text)?;
        if proposals.is_empty() {
            return Ok(0);
        }
        let _lock = self.lock(!dry_run, !dry_run)?;
        let mut decisions = self.replay_decisions(!dry_run)?;
        let mut additions = BTreeMap::<u64, Decision>::new();
        for decision in proposals {
            let existing = decisions
                .entries
                .get(&decision.n)
                .map(|stored| &stored.original)
                .or_else(|| additions.get(&decision.n));
            match existing {
                Some(original) if original == &decision => {}
                Some(_) => {
                    return Err(input_error(format!(
                        "decision {} already exists with different contents",
                        decision.n
                    )));
                }
                None => {
                    additions.insert(decision.n, decision);
                }
            }
        }
        let count = additions.len();
        for decision in additions.into_values() {
            self.record_decision(&mut decisions, Event::Add { decision }, dry_run)?;
        }
        Ok(count)
    }

    fn decision_journal(&self) -> Journal<'_> {
        Journal::path(
            &self.dir,
            "decisions.jsonl",
            "decisions.pending",
            "decision history",
        )
    }

    pub(crate) fn replay_decisions(&self, recover: bool) -> io::Result<Decisions> {
        self.replay_decisions_with_times(recover, None)
    }

    pub(crate) fn replay_decisions_with_times(
        &self,
        recover: bool,
        times: Option<&EventTimes>,
    ) -> io::Result<Decisions> {
        let mut decisions = Decisions::default();
        let journal = self.decision_journal();
        let saved: Head = read_json(&self.dir.join(CHECKPOINT))?.unwrap_or_default();
        if saved.sequence == 0 && saved.sha256.is_some() {
            return Err(invalid("invalid decision history checkpoint"));
        }
        let suffix = journal.replay(recover, |record: Record<Entry>, line| {
            let event = times.map(|_| record.entry.event.report_event());
            decisions.apply(record, line)?;
            if saved.sequence == decisions.head.sequence && saved.sha256 != decisions.head.sha256 {
                return Err(invalid("checkpoint checksum mismatch"));
            }
            if let (Some(times), Some((n, kind))) = (times, event) {
                let digest = decisions.head.sha256.as_deref().expect("replayed decision");
                decisions.report_events.push(ReportDecisionEvent {
                    n,
                    kind,
                    at: times.get(digest)?,
                });
            }
            Ok(())
        })?;
        if saved.sequence > decisions.head.sequence {
            return Err(journal.bad_line(
                decisions.head.sequence + 1,
                "record missing from decision history",
            ));
        }
        journal.append(&suffix)?;
        Ok(decisions)
    }

    fn record_decision(
        &self,
        decisions: &mut Decisions,
        event: Event,
        dry_run: bool,
    ) -> io::Result<()> {
        let record = Record::new(Entry {
            sequence: decisions
                .head
                .sequence
                .checked_add(1)
                .ok_or_else(|| invalid("decision history sequence exhausted"))?,
            previous_sha256: decisions.head.sha256.clone(),
            event,
        })?;
        let line = record.line()?;
        decisions.apply(record, &line)?;
        if !dry_run {
            EventTimes::write(
                &self.dir,
                decisions.head.sha256.as_deref().expect("appended decision"),
                self.now(),
            )?;
            let journal = self.decision_journal();
            journal.stage_and_append(&line)?;
            write_atomic(&self.dir, CHECKPOINT, &serde_json::to_vec(&decisions.head)?)?;
            journal.clear_stage()?;
        }
        Ok(())
    }
}

fn parse_markdown(text: &str) -> io::Result<Vec<Decision>> {
    let mut decisions = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let decision = parse_line(line.trim())
            .and_then(|decision| {
                if let Some(decision) = &decision {
                    decision.validate()?;
                }
                Ok(decision)
            })
            .map_err(|error| input_error(format!("Markdown line {}: {error}", index + 1)))?;
        decisions.extend(decision);
    }
    Ok(decisions)
}

fn parse_line(line: &str) -> io::Result<Option<Decision>> {
    if let Some(cells) = line.strip_prefix('|') {
        let cells = table_cells(cells.strip_suffix('|').unwrap_or(cells));
        let number = cells[0].trim();
        if !is_number(number) {
            return Ok(None);
        }
        let [n, date, text, status] = cells.as_slice() else {
            return Err(input_error(
                "decision tables need number, date, text and status",
            ));
        };
        let status = match status.trim() {
            "active" => DecisionStatus::Active,
            "removed" => DecisionStatus::Removed,
            "superseded" => DecisionStatus::Superseded,
            _ => {
                return Err(input_error(
                    "decision status must be active, removed or superseded",
                ))
            }
        };
        let text = text.trim().to_owned();
        let links = if status == DecisionStatus::Removed {
            markdown_removed_links(&text)
        } else {
            Vec::new()
        };
        let date = date.trim();
        Ok(Some(Decision {
            n: number_arg(n.trim())?,
            date: (!date.is_empty()).then(|| date.to_owned()),
            text,
            status,
            links,
        }))
    } else if let Some((n, text)) = line.split_once('.').filter(|(n, _)| is_number(n)) {
        if !text.is_empty() && !text.starts_with(char::is_whitespace) {
            return Ok(None);
        }
        Ok(Some(Decision {
            n: number_arg(n)?,
            date: None,
            text: text.trim().to_owned(),
            status: DecisionStatus::Active,
            links: Vec::new(),
        }))
    } else {
        Ok(None)
    }
}

fn table_cells(text: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                cell.push('|');
            }
            '|' => cells.push(std::mem::take(&mut cell)),
            _ => cell.push(ch),
        }
    }
    cells.push(cell);
    cells
}

fn markdown_removed_links(text: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut rest = text;
    while let Some((_, code)) = rest.split_once('`') {
        let Some((term, after)) = code.split_once('`') else {
            break;
        };
        if !term.trim().is_empty() {
            links.push(format!("{REMOVED_LINK}{}", term.trim()));
        }
        rest = after;
    }
    if links.is_empty() {
        links.push(format!("{REMOVED_LINK}{text}"));
    }
    links
}

fn is_number(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub fn number_arg(value: &str) -> io::Result<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| input_error("expected a positive decision number"))
}

pub fn no_decision(n: u64) -> io::Error {
    input_error(format!("no decision with number {n}"))
}

fn input_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
