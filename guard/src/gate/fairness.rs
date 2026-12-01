use std::collections::BTreeMap;

use chrono::{DateTime, TimeDelta, Utc};

use crate::config::GateConfig;

use super::QueuedTicket;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Reserved(DateTime<Utc>, u64),
    Ordinary(i128, u64),
}

pub(super) fn next(
    queued: &[QueuedTicket],
    now: DateTime<Utc>,
    config: &GateConfig,
    free: &BTreeMap<String, u64>,
    project_weight: &BTreeMap<String, u64>,
) -> Option<usize> {
    let starvation = TimeDelta::seconds(config.starvation_seconds);
    let eligible = queued
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.reason.is_none());

    // Each pool keeps its oldest reservation even when its current limit is too low.
    let mut reserved = BTreeMap::new();
    for (_, entry) in eligible.clone() {
        let ticket = &entry.ticket;
        if now - ticket.created_at > starvation {
            let age = (ticket.created_at, ticket.seq);
            let oldest = reserved.entry(ticket.class.as_str()).or_insert(age);
            *oldest = (*oldest).min(age);
        }
    }

    eligible
        .filter_map(|(index, entry)| {
            let ticket = &entry.ticket;
            if *free.get(&ticket.class)? < u64::from(ticket.weight) {
                return None;
            }
            let priority = match reserved.get(ticket.class.as_str()) {
                Some(&oldest) if oldest == (ticket.created_at, ticket.seq) => {
                    Priority::Reserved(ticket.created_at, ticket.seq)
                }
                Some(_) => return None,
                None => {
                    let weight = project_weight
                        .get(&ticket.project)
                        .copied()
                        .unwrap_or_default();
                    let waited = (now - ticket.created_at).num_seconds().max(0);
                    let score = i128::from(weight) * i128::from(config.aging_seconds_per_slot)
                        - i128::from(waited);
                    Priority::Ordinary(score, ticket.seq)
                }
            };
            Some((priority, index))
        })
        .min()
        .map(|(_, index)| index)
}
