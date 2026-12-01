use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use chrono::{DateTime, Utc};
use oxidepm_adapter_proto::text::has_control;
use oxidepm_core::fsutil::write_atomic;
use oxidepm_core::validate::check_tag;
use rustix::io::retry_on_intr;
use rustix::rand::{getrandom, GetRandomFlags};
use serde::{Deserialize, Serialize};

use crate::config::{valid_tag, Config, GateConfig, MAX_GATE_LEASE_SECONDS};

use super::{
    fairness, lease, Change, Env, GateError, JobLog, Outcome, Request, Submitted, Ticket,
    TicketState,
};

const STATE_FILE: &str = "gate.json";
const SCHEMA_VERSION: u32 = 1;
const SEQUENCE_DIGITS: usize = 20;

/// An in-memory queue. The caller supplies the clock and admission rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    config: GateConfig,
    ceilings: BTreeMap<String, u32>,
    next_seq: u64,
    queued: Vec<QueuedTicket>,
    running: Vec<Ticket>,
    pending_history: VecDeque<Ticket>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueuedTicket {
    pub ticket: Ticket,
    /// Current hold, freeze or configuration reason, evaluated on each tick.
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Snapshot<'a> {
    pub queued: &'a [QueuedTicket],
    pub running: &'a [Ticket],
}

#[derive(Deserialize, Serialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct Persisted<T> {
    schema_version: u32,
    next_seq: u64,
    tickets: Vec<T>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_history: Vec<T>,
}

impl Gate {
    /// Restore active tickets with their original sequence and absolute lease deadlines.
    /// Invalid state is set aside before starting with an empty queue.
    pub fn load(state_dir: &Path, config: &Config) -> io::Result<Self> {
        Self::read_state(state_dir, config, true)
    }

    /// Read a snapshot for a preview without doing any recovery writes.
    pub fn read(state_dir: &Path, config: &Config) -> io::Result<Self> {
        Self::read_state(state_dir, config, false)
    }

    fn read_state(state_dir: &Path, config: &Config, repair: bool) -> io::Result<Self> {
        let mut gate = Self::new(config);
        let path = state_dir.join(STATE_FILE);
        let persisted = match Persisted::read(&path) {
            Ok(persisted) => persisted,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(gate),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                eprintln!("guard: ignoring {STATE_FILE}: {error}");
                if repair {
                    if let Err(error) = fs::rename(&path, state_dir.join("gate.json.bad")) {
                        eprintln!("guard: could not move {STATE_FILE} to gate.json.bad: {error}");
                    }
                }
                return Ok(gate);
            }
            Err(error) => return Err(error),
        };

        gate.next_seq = persisted.next_seq;
        gate.pending_history = persisted.pending_history.into();
        for ticket in persisted.tickets {
            match ticket.state {
                TicketState::Queued => gate.queued.push(QueuedTicket {
                    ticket,
                    reason: None,
                }),
                TicketState::Running => gate.running.push(ticket),
                TicketState::Done => unreachable!("committed queue contains only active tickets"),
            }
        }
        gate.queued.sort_by_key(|entry| entry.ticket.seq);
        Ok(gate)
    }

    /// Commit active tickets and unlogged finishes atomically.
    pub fn save(&self, state_dir: &Path) -> io::Result<()> {
        let persisted = Persisted {
            schema_version: SCHEMA_VERSION,
            next_seq: self.next_seq,
            tickets: self
                .queued
                .iter()
                .map(|entry| &entry.ticket)
                .chain(&self.running)
                .collect(),
            pending_history: self.pending_history.iter().collect(),
        };
        let mut bytes = serde_json::to_vec(&persisted)?;
        bytes.push(b'\n');
        write_atomic(&state_dir.join(STATE_FILE), &bytes, true)
    }

    /// Create an empty gate from validated Guard settings.
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.gate.clone(),
            ceilings: config
                .slot_rules
                .iter()
                .map(|(class, rule)| (class.clone(), rule.max_slots))
                .collect(),
            next_seq: 1,
            queued: Vec::new(),
            running: Vec::new(),
            pending_history: VecDeque::new(),
        }
    }

    /// Backpressure new requests if the job log cannot keep up.
    pub fn history_full(&self) -> bool {
        self.pending_history.len() >= self.config.max_queue as usize
    }

    /// Log a committed finish before removing it from the persisted snapshot.
    pub fn flush_history(&mut self, state_dir: &Path, log: &JobLog) -> io::Result<()> {
        while let Some(ticket) = self.pending_history.front() {
            log.append(ticket)?;
            let ticket = self.pending_history.pop_front().expect("pending finish");
            if let Err(error) = self.save(state_dir) {
                self.pending_history.push_front(ticket);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Enqueue a request. Grants are made by `tick`.
    pub fn submit(
        &mut self,
        request: Request,
        now: DateTime<Utc>,
        env: &Env<'_>,
    ) -> Result<Submitted, GateError> {
        let ceiling = self.ceilings.get(&request.class).ok_or_else(|| {
            GateError::new("E_GUARD_GATE_POOL", "class is not a configured slot pool")
        })?;
        if !(1..=*ceiling).contains(&request.weight) {
            return Err(GateError::new(
                "E_GUARD_GATE_WEIGHT",
                format!("weight must be positive and at most the pool ceiling ({ceiling})"),
            ));
        }
        let mut ticket = Ticket {
            id: String::new(),
            seq: self.next_seq,
            project: request.project,
            class: request.class,
            weight: request.weight,
            tags: request.tags,
            lane: request.lane,
            label: request.label,
            log_path: request.log_path,
            created_at: now,
            state: TicketState::Queued,
            granted_at: None,
            lease_expires_at: None,
            finished_at: None,
            exit_code: None,
            outcome: None,
            lease_seconds: request.lease_seconds,
        };
        ticket.validate_details()?;
        if self.queued.len() >= self.config.max_queue as usize
            || self
                .queued
                .iter()
                .filter(|queued| queued.ticket.project == ticket.project)
                .count()
                >= self.config.max_queue_per_project as usize
        {
            return Err(GateError::new("E_GUARD_GATE_FULL", "queue limit reached"));
        }

        let next_seq = self
            .next_seq
            .checked_add(1)
            .ok_or_else(|| GateError::new("E_GUARD_GATE_FULL", "ticket sequence exhausted"))?;
        ticket.id = new_id(ticket.seq)?;
        let id = ticket.id.clone();
        let reason = queue_reason(&ticket, &self.ceilings, env);
        self.queued.push(QueuedTicket { ticket, reason });
        self.next_seq = next_seq;
        Ok(Submitted { id })
    }

    /// Reclaim expired leases, refresh queue reasons, and grant available slots.
    pub fn tick(&mut self, now: DateTime<Utc>, env: &Env<'_>) -> Vec<Change> {
        let mut changes: Vec<_> = self
            .running
            .extract_if(.., |ticket| lease::expired(ticket, now))
            .map(|ticket| ticket.finish(now, None, Outcome::LeaseExpired))
            .collect();
        self.pending_history
            .extend(changes.iter().filter_map(|change| match change {
                Change::Finished(ticket) => Some(ticket.clone()),
                _ => None,
            }));
        for queued in &mut self.queued {
            let reason = queue_reason(&queued.ticket, &self.ceilings, env);
            if reason != queued.reason {
                queued.reason = reason.clone();
                changes.push(Change::QueueReasonChanged {
                    id: queued.ticket.id.clone(),
                    reason,
                });
            }
        }
        if env.frozen || self.queued.is_empty() {
            return changes;
        }

        let mut free: BTreeMap<_, _> = env
            .slots
            .iter()
            .map(|(class, limit)| (class.clone(), u64::from(*limit)))
            .collect();
        let mut project_weight = BTreeMap::new();
        for ticket in &self.running {
            let weight = u64::from(ticket.weight);
            if let Some(slots) = free.get_mut(&ticket.class) {
                *slots = slots.saturating_sub(weight);
            }
            *project_weight.entry(ticket.project.clone()).or_default() += weight;
        }

        while let Some(index) =
            fairness::next(&self.queued, now, &self.config, &free, &project_weight)
        {
            let mut ticket = self.queued.remove(index).ticket;
            let duration = ticket.lease_seconds.unwrap_or(self.config.lease_seconds);
            ticket.state = TicketState::Running;
            ticket.granted_at = Some(now);
            ticket.lease_expires_at = Some(lease::deadline(now, duration));

            let weight = u64::from(ticket.weight);
            *free
                .get_mut(&ticket.class)
                .expect("grant requires a slot pool") -= weight;
            *project_weight.entry(ticket.project.clone()).or_default() += weight;
            changes.push(Change::Granted(ticket.clone()));
            self.running.push(ticket);
        }
        changes
    }

    /// Finish a live lease. An absent exit code records a successful release.
    pub fn release(
        &mut self,
        id: &str,
        exit_code: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<Change, GateError> {
        let index = self.live_lease(id, now)?;
        let outcome = match exit_code {
            None | Some(0) => Outcome::Done,
            Some(_) => Outcome::Failed,
        };
        let change = self.running.remove(index).finish(now, exit_code, outcome);
        self.keep_finish(&change);
        Ok(change)
    }

    /// Extend a live lease from the supplied time, subject to the grant's deadline cap.
    pub fn renew(
        &mut self,
        id: &str,
        extra_seconds: i64,
        now: DateTime<Utc>,
    ) -> Result<DateTime<Utc>, GateError> {
        let index = self.live_lease(id, now)?;
        lease::validate_duration(extra_seconds)?;
        Ok(lease::renew(&mut self.running[index], extra_seconds, now))
    }

    /// Remove a waiting ticket. A running ticket stays leased until release or expiry.
    pub fn cancel(&mut self, id: &str, now: DateTime<Utc>) -> Result<Change, GateError> {
        if let Some(index) = self.queued.iter().position(|entry| entry.ticket.id == id) {
            let ticket = self.queued.remove(index).ticket;
            let change = ticket.finish(now, None, Outcome::Cancelled);
            self.keep_finish(&change);
            Ok(change)
        } else if self.running.iter().any(|ticket| ticket.id == id) {
            Err(GateError::state("only queued tickets can be cancelled"))
        } else {
            Err(GateError::unknown())
        }
    }

    pub fn snapshot(&self) -> Snapshot<'_> {
        Snapshot {
            queued: &self.queued,
            running: &self.running,
        }
    }

    fn keep_finish(&mut self, change: &Change) {
        if let Change::Finished(ticket) = change {
            self.pending_history.push_back(ticket.clone());
        }
    }

    fn live_lease(&self, id: &str, now: DateTime<Utc>) -> Result<usize, GateError> {
        if let Some(index) = self.running.iter().position(|ticket| ticket.id == id) {
            if lease::expired(&self.running[index], now) {
                return Err(GateError::state("ticket lease has expired"));
            }
            Ok(index)
        } else if self.queued.iter().any(|entry| entry.ticket.id == id) {
            Err(GateError::state("ticket is still queued"))
        } else {
            Err(GateError::unknown())
        }
    }
}

impl Persisted<Ticket> {
    fn read(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|error| {
                if error.raw_os_error() == Some(libc::ELOOP) {
                    io::Error::new(io::ErrorKind::InvalidData, "gate state is a symbolic link")
                } else {
                    error
                }
            })?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gate state must be a regular file with owner-only permissions",
            ));
        }
        let persisted: Self = serde_json::from_reader(BufReader::new(file)).map_err(|error| {
            if error.is_io() {
                error.into()
            } else {
                io::Error::new(io::ErrorKind::InvalidData, error)
            }
        })?;
        if persisted.schema_version != SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported gate state schema version {}",
                    persisted.schema_version
                ),
            ));
        }
        if persisted.next_seq == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid next ticket sequence",
            ));
        }
        let mut sequences = BTreeSet::new();
        for ticket in &persisted.tickets {
            if ticket.seq >= persisted.next_seq
                || !sequences.insert(ticket.seq)
                || !ticket.valid_state(false)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid active ticket at sequence {}", ticket.seq),
                ));
            }
        }
        for ticket in &persisted.pending_history {
            if ticket.seq >= persisted.next_seq
                || !sequences.insert(ticket.seq)
                || !ticket.valid_state(true)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid finished ticket at sequence {}", ticket.seq),
                ));
            }
        }
        Ok(persisted)
    }
}

impl Ticket {
    fn valid_state(&self, finished: bool) -> bool {
        if self.seq == 0
            || self.weight == 0
            || check_tag(&self.class).is_err()
            || self.validate_details().is_err()
        {
            return false;
        }
        let Some((prefix, random)) = self.id.split_once('-') else {
            return false;
        };
        if prefix != format!("t{:0SEQUENCE_DIGITS$}", self.seq)
            || random.len() != 8
            || !random.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return false;
        }
        let valid_lease = match (self.granted_at, self.lease_expires_at) {
            (Some(granted), Some(expires)) => {
                granted <= expires && expires <= lease::deadline(granted, MAX_GATE_LEASE_SECONDS)
            }
            _ => false,
        };
        let no_lease = self.granted_at.is_none() && self.lease_expires_at.is_none();
        if !finished {
            return self.finished_at.is_none()
                && self.exit_code.is_none()
                && self.outcome.is_none()
                && match self.state {
                    TicketState::Queued => no_lease,
                    TicketState::Running => valid_lease,
                    TicketState::Done => false,
                };
        }
        self.state == TicketState::Done
            && self.finished_at.is_some()
            && match self.outcome {
                Some(Outcome::Cancelled) => no_lease && self.exit_code.is_none(),
                Some(Outcome::LeaseExpired) => valid_lease && self.exit_code.is_none(),
                Some(Outcome::Done) => valid_lease && matches!(self.exit_code, None | Some(0)),
                Some(Outcome::Failed) => {
                    valid_lease && self.exit_code.is_some_and(|code| code != 0)
                }
                None => false,
            }
    }

    fn validate_details(&self) -> Result<(), GateError> {
        if check_tag(&self.project).is_err()
            || self
                .lane
                .as_ref()
                .is_some_and(|lane| check_tag(lane).is_err())
        {
            return Err(GateError::state("project and lane must be valid names"));
        }
        if !self.tags.iter().all(|tag| valid_tag(tag)) {
            return Err(GateError::state("ticket contains an invalid tag"));
        }
        if self.label.len() > 64 || has_control(&self.label, false) {
            return Err(GateError::state(
                "label must be at most 64 bytes without control characters",
            ));
        }
        if self
            .log_path
            .as_ref()
            .is_some_and(|path| path.len() > 512 || !Path::new(path).is_absolute())
        {
            return Err(GateError::state(
                "log path must be absolute and at most 512 bytes",
            ));
        }
        if let Some(seconds) = self.lease_seconds {
            lease::validate_duration(seconds)?;
        }
        Ok(())
    }

    fn finish(mut self, now: DateTime<Utc>, exit_code: Option<i32>, outcome: Outcome) -> Change {
        self.state = TicketState::Done;
        self.finished_at = Some(now);
        self.exit_code = exit_code;
        self.outcome = Some(outcome);
        Change::Finished(self)
    }
}

fn queue_reason(
    ticket: &Ticket,
    ceilings: &BTreeMap<String, u32>,
    env: &Env<'_>,
) -> Option<String> {
    if let Some(reason) = (env.hold_reason)(ticket) {
        return Some(format!("held: {reason}"));
    }
    if env.frozen {
        return Some("machine_frozen".to_owned());
    }
    match ceilings.get(&ticket.class) {
        None => Some("pool_unavailable".to_owned()),
        Some(&ceiling) if ticket.weight > ceiling => Some("weight_above_pool_ceiling".to_owned()),
        Some(_) => None,
    }
}

fn new_id(seq: u64) -> Result<String, GateError> {
    let mut random = [0; 4];
    // Linux fills small requests from the initialized random source in one call.
    let count = retry_on_intr(|| getrandom(&mut random, GetRandomFlags::empty()))
        .map_err(|error| GateError::state(format!("could not generate ticket ID: {error}")))?;
    if count != random.len() {
        return Err(GateError::state("could not generate ticket ID"));
    }
    Ok(format!(
        "t{seq:0SEQUENCE_DIGITS$}-{:08x}",
        u32::from_be_bytes(random)
    ))
}
