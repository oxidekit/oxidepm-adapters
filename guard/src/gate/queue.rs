use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use oxidepm_adapter_proto::text::has_control;
use oxidepm_core::validate::check_tag;
use rustix::io::retry_on_intr;
use rustix::rand::{getrandom, GetRandomFlags};
use serde::Serialize;

use crate::config::{valid_tag, Config, GateConfig};

use super::{
    fairness, lease, Change, Env, GateError, Outcome, Request, Submitted, Ticket, TicketState,
};

/// An in-memory queue. The caller supplies the clock and admission rules.
#[derive(Debug, Clone)]
pub struct Gate {
    config: GateConfig,
    ceilings: BTreeMap<String, u32>,
    next_seq: u64,
    queued: Vec<QueuedTicket>,
    running: Vec<Ticket>,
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

impl Gate {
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
        }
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
        Ok(self.running.remove(index).finish(now, exit_code, outcome))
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
            Ok(ticket.finish(now, None, Outcome::Cancelled))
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

impl Ticket {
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
    Ok(format!("t{seq:020}-{:08x}", u32::from_be_bytes(random)))
}
