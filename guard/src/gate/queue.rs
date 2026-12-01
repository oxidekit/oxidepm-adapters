use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use chrono::{DateTime, Utc};
use oxidepm_adapter_proto::text::has_control;
use oxidepm_core::fsutil::write_atomic;
use oxidepm_core::validate::check_tag;
use serde::{Deserialize, Serialize};

use crate::config::{valid_tag, Config, GateConfig, RetryConfig, MAX_GATE_LEASE_SECONDS};

use super::{
    fairness, lease, random_u32, retry, Change, Env, GateError, JobLog, Outcome, Request,
    RetryRelease, Submitted, Ticket, TicketState, Yields,
};

const STATE_FILE: &str = "gate.json";
const SCHEMA_VERSION: u32 = 1;
const SEQUENCE_DIGITS: usize = 20;

/// An in-memory queue. The caller supplies the clock and admission rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    config: GateConfig,
    retry: BTreeMap<String, RetryConfig>,
    ceilings: BTreeMap<String, u32>,
    next_seq: u64,
    queued: Vec<QueuedTicket>,
    running: Vec<Ticket>,
    pending_history: VecDeque<Ticket>,
    yield_idle_since: BTreeMap<String, DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueuedTicket {
    pub ticket: Ticket,
    /// Current reason this ticket cannot be granted, evaluated on each tick.
    pub reason: Option<String>,
}

impl QueuedTicket {
    fn update_reason(&mut self, reason: Option<String>, changes: &mut Vec<Change>) {
        if self.reason != reason {
            self.reason = reason.clone();
            changes.push(Change::QueueReasonChanged {
                id: self.ticket.id.clone(),
                reason,
            });
        }
    }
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    yield_idle_since: BTreeMap<String, DateTime<Utc>>,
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
        gate.yield_idle_since = persisted.yield_idle_since;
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
            yield_idle_since: self.yield_idle_since.clone(),
        };
        let mut bytes = serde_json::to_vec(&persisted)?;
        bytes.push(b'\n');
        write_atomic(&state_dir.join(STATE_FILE), &bytes, true)
    }

    /// Create an empty gate from validated Guard settings.
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.gate.clone(),
            retry: config.retry.clone(),
            ceilings: config
                .slot_rules
                .iter()
                .map(|(class, rule)| (class.clone(), rule.max_slots))
                .collect(),
            next_seq: 1,
            queued: Vec::new(),
            running: Vec::new(),
            pending_history: VecDeque::new(),
            yield_idle_since: BTreeMap::new(),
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
        let retry = request
            .retry
            .as_ref()
            .map(|name| {
                self.retry.get(name).copied().ok_or_else(|| {
                    GateError::new("E_GUARD_GATE_RETRY", "retry policy is not configured")
                })
            })
            .transpose()?;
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
            job_id: None,
            attempt: 1,
            not_before: None,
            mutex: request.mutex,
            retry,
            earlier_logs: Vec::new(),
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
        ticket.job_id = retry.map(|_| id.clone());
        let reason = queue_reason(&ticket, now, &self.ceilings, &self.busy_mutexes(), env);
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
        let busy = self.busy_mutexes();
        if self.queued.is_empty() {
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

        for queued in &mut self.queued {
            let ticket = &queued.ticket;
            let reason = queue_reason(ticket, now, &self.ceilings, &busy, env).or_else(|| {
                let used = project_weight.get(&ticket.project).copied().unwrap_or(0);
                env.project_caps
                    .reason(&ticket.project, used + u64::from(ticket.weight))
            });
            queued.update_reason(reason, &mut changes);
        }

        while let Some(index) = fairness::next(
            &self.queued,
            now,
            &self.config,
            &free,
            &project_weight,
            env.project_caps,
        ) {
            let mut ticket = self.queued.remove(index).ticket;
            let duration = ticket.lease_seconds.unwrap_or(self.config.lease_seconds);
            ticket.state = TicketState::Running;
            ticket.not_before = None;
            ticket.granted_at = Some(now);
            ticket.lease_expires_at = Some(lease::deadline(now, duration));

            let weight = u64::from(ticket.weight);
            *free
                .get_mut(&ticket.class)
                .expect("grant requires a slot pool") -= weight;
            let used = project_weight.entry(ticket.project.clone()).or_default();
            *used += weight;
            changes.push(Change::Granted(ticket.clone()));
            if ticket.mutex.is_some() || env.project_caps.limit_for(&ticket.project).is_some() {
                for queued in self
                    .queued
                    .iter_mut()
                    .filter(|entry| entry.reason.is_none())
                {
                    let waiting = &queued.ticket;
                    let reason = match &ticket.mutex {
                        Some(key) if waiting.mutex.as_ref() == Some(key) => Some(mutex_reason(key)),
                        _ if waiting.project == ticket.project => env
                            .project_caps
                            .reason(&waiting.project, *used + u64::from(waiting.weight)),
                        _ => None,
                    };
                    queued.update_reason(reason, &mut changes);
                }
            }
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

    /// Finish one conflicting attempt and queue another if the job has tries left.
    pub fn release_conflict(
        &mut self,
        id: &str,
        exit_code: i32,
        next_log: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<RetryRelease, GateError> {
        let index = self.live_lease(id, now)?;
        let current = &self.running[index];
        let config = current.retry.ok_or_else(|| {
            GateError::new(
                "E_GUARD_GATE_RETRY",
                "conflict release needs a retry policy",
            )
        })?;
        if exit_code == 0 {
            return Err(GateError::new(
                "E_GUARD_GATE_RETRY",
                "conflict release needs a nonzero exit code",
            ));
        }
        validate_log_path(next_log.as_deref())?;
        if i64::from(current.attempt) >= config.max_attempts {
            let change = self
                .running
                .remove(index)
                .finish(now, Some(exit_code), Outcome::RetryCap);
            self.keep_finish(&change);
            return Ok(RetryRelease::Capped);
        }

        let seq = self.next_seq;
        let next_seq = seq
            .checked_add(1)
            .ok_or_else(|| GateError::new("E_GUARD_GATE_FULL", "ticket sequence exhausted"))?;
        let delay = retry::backoff(config, current.attempt)?;
        let mut next = current.clone();
        next.id = new_id(seq)?;
        next.seq = seq;
        next.attempt += 1;
        next.earlier_logs.push(current.log_path.clone());
        if let Some(next_log) = next_log {
            next.log_path = Some(next_log);
        }
        next.created_at = now;
        next.not_before = Some(
            now.checked_add_signed(delay)
                .unwrap_or(DateTime::<Utc>::MAX_UTC),
        );
        next.state = TicketState::Queued;
        next.granted_at = None;
        next.lease_expires_at = None;
        let id = next.id.clone();

        let change = self
            .running
            .remove(index)
            .finish(now, Some(exit_code), Outcome::RetryBackoff);
        self.keep_finish(&change);
        self.queued.push(QueuedTicket {
            ticket: next,
            reason: Some("retry_backoff".to_owned()),
        });
        self.next_seq = next_seq;
        Ok(RetryRelease::Queued { id })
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

    /// Keep completion times with the ticket snapshot so a restart can finish a done yield.
    pub fn record_yield_finishes(&mut self, yields: &Yields) {
        let projects = yields.done_projects();
        self.yield_idle_since
            .retain(|project, _| projects.contains(project.as_str()));
        for ticket in self
            .pending_history
            .iter()
            .filter(|ticket| projects.contains(ticket.project.as_str()))
        {
            let finished = if ticket.outcome == Some(Outcome::LeaseExpired) {
                ticket.lease_expires_at
            } else {
                ticket.finished_at
            };
            if let Some(finished) = finished {
                let last = self
                    .yield_idle_since
                    .entry(ticket.project.clone())
                    .or_insert(finished);
                *last = (*last).max(finished);
            }
        }
    }

    pub(super) fn yield_idle_since(&self, project: &str) -> Option<DateTime<Utc>> {
        self.yield_idle_since.get(project).copied()
    }

    fn keep_finish(&mut self, change: &Change) {
        if let Change::Finished(ticket) = change {
            self.pending_history.push_back(ticket.clone());
        }
    }

    fn busy_mutexes(&self) -> BTreeSet<String> {
        self.running
            .iter()
            .filter_map(|ticket| ticket.mutex.clone())
            .collect()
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
        let mut mutexes = BTreeSet::new();
        for ticket in &persisted.tickets {
            if ticket.seq >= persisted.next_seq
                || !sequences.insert(ticket.seq)
                || !ticket.valid_state(false)
                || (ticket.state == TicketState::Running
                    && ticket
                        .mutex
                        .as_ref()
                        .is_some_and(|key| !mutexes.insert(key)))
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
            || id_sequence(&self.id) != Some(self.seq)
            || !self.valid_attempt()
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
                Some(Outcome::Failed | Outcome::RetryBackoff | Outcome::RetryCap) => {
                    valid_lease && self.exit_code.is_some_and(|code| code != 0)
                }
                None => false,
            }
    }

    fn valid_attempt(&self) -> bool {
        let Some(policy) = self.retry else {
            return self.job_id.is_none()
                && self.attempt == 1
                && self.earlier_logs.is_empty()
                && self.not_before.is_none()
                && !matches!(
                    self.outcome,
                    Some(Outcome::RetryBackoff | Outcome::RetryCap)
                );
        };
        let attempt = i64::from(self.attempt);
        policy.validate().is_ok()
            && (1..=policy.max_attempts).contains(&attempt)
            && self.earlier_logs.len() + 1 == self.attempt as usize
            && self
                .earlier_logs
                .iter()
                .all(|path| validate_log_path(path.as_deref()).is_ok())
            && self.job_id.as_deref().is_some_and(|id| {
                if self.attempt == 1 {
                    id == self.id
                } else {
                    id_sequence(id).is_some_and(|seq| seq != 0 && seq < self.seq)
                }
            })
            && self.not_before.is_some() == (self.attempt > 1 && self.state == TicketState::Queued)
            && match self.outcome {
                Some(Outcome::RetryBackoff) => attempt < policy.max_attempts,
                Some(Outcome::RetryCap) => attempt == policy.max_attempts,
                _ => true,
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
        validate_log_path(self.log_path.as_deref())?;
        if self
            .mutex
            .as_ref()
            .is_some_and(|key| check_tag(key).is_err())
        {
            return Err(GateError::state("mutex key must be a valid name"));
        }
        if let Some(seconds) = self.lease_seconds {
            lease::validate_duration(seconds)?;
        }
        Ok(())
    }

    fn finish(mut self, now: DateTime<Utc>, exit_code: Option<i32>, outcome: Outcome) -> Change {
        self.state = TicketState::Done;
        self.not_before = None;
        self.finished_at = Some(now);
        self.exit_code = exit_code;
        self.outcome = Some(outcome);
        Change::Finished(self)
    }
}

fn queue_reason(
    ticket: &Ticket,
    now: DateTime<Utc>,
    ceilings: &BTreeMap<String, u32>,
    busy_mutexes: &BTreeSet<String>,
    env: &Env<'_>,
) -> Option<String> {
    if ticket.not_before.is_some_and(|deadline| now < deadline) {
        return Some("retry_backoff".to_owned());
    }
    if let Some(reason) = (env.hold_reason)(ticket) {
        return Some(format!("held: {reason}"));
    }
    if let Some(reason) = ticket.lane.as_deref().and_then(env.lane_hold_reason) {
        return Some(reason.to_owned());
    }
    if env.frozen {
        return Some("machine_frozen".to_owned());
    }
    match ceilings.get(&ticket.class) {
        None => Some("pool_unavailable".to_owned()),
        Some(&ceiling) if ticket.weight > ceiling => Some("weight_above_pool_ceiling".to_owned()),
        Some(_) => ticket
            .mutex
            .as_ref()
            .filter(|key| busy_mutexes.contains(*key))
            .map(|key| mutex_reason(key)),
    }
}

fn mutex_reason(key: &str) -> String {
    format!("mutex_{key}_busy")
}

fn validate_log_path(path: Option<&str>) -> Result<(), GateError> {
    if path.is_some_and(|path| path.len() > 512 || !Path::new(path).is_absolute()) {
        return Err(GateError::state(
            "log path must be absolute and at most 512 bytes",
        ));
    }
    Ok(())
}

fn id_sequence(id: &str) -> Option<u64> {
    let (sequence, random) = id.strip_prefix('t')?.split_once('-')?;
    if sequence.len() != SEQUENCE_DIGITS
        || !sequence.bytes().all(|byte| byte.is_ascii_digit())
        || random.len() != 8
        || !random.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    sequence.parse().ok()
}

fn new_id(seq: u64) -> Result<String, GateError> {
    Ok(format!("t{seq:0SEQUENCE_DIGITS$}-{:08x}", random_u32()?))
}
