use std::collections::BTreeMap;

use oxidepm_time::{SignedDuration, Timestamp};

use crate::config::GateConfig;

use super::{ProjectCaps, QueuedTicket};

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Reserved(Timestamp, u64),
    Ordinary(i128, u64),
}

pub(super) fn next(
    queued: &[QueuedTicket],
    now: Timestamp,
    config: &GateConfig,
    free: &BTreeMap<String, u64>,
    project_weight: &BTreeMap<String, u64>,
    project_caps: &ProjectCaps<'_>,
) -> Option<usize> {
    let starvation = SignedDuration::from_secs(config.starvation_seconds);
    let eligible = queued
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.reason.is_none());

    // Each pool keeps its oldest reservation even when its current limit is too low.
    let mut reserved = BTreeMap::new();
    for (_, entry) in eligible.clone() {
        let ticket = &entry.ticket;
        if now - ticket.created_at > starvation {
            let rank = (
                !project_caps.has_priority(&ticket.project),
                ticket.created_at,
                ticket.seq,
            );
            let oldest = reserved.entry(ticket.class.as_str()).or_insert(rank);
            *oldest = (*oldest).min(rank);
        }
    }

    eligible
        .filter_map(|(index, entry)| {
            let ticket = &entry.ticket;
            if *free.get(&ticket.class)? < u64::from(ticket.weight) {
                return None;
            }
            let ordinary = !project_caps.has_priority(&ticket.project);
            // A reservation can protect its pool from tickets at or below its priority.
            let priority = match reserved.get(ticket.class.as_str()) {
                Some(&oldest) if oldest == (ordinary, ticket.created_at, ticket.seq) => {
                    Priority::Reserved(ticket.created_at, ticket.seq)
                }
                Some(&(reserved_ordinary, ..)) if reserved_ordinary <= ordinary => return None,
                _ => {
                    let weight = project_weight
                        .get(&ticket.project)
                        .copied()
                        .unwrap_or_default();
                    let waited = (now - ticket.created_at).as_secs().max(0);
                    let score = i128::from(weight) * i128::from(config.aging_seconds_per_slot)
                        - i128::from(waited);
                    Priority::Ordinary(score, ticket.seq)
                }
            };
            Some(((ordinary, priority), index))
        })
        .min()
        .map(|(_, index)| index)
}
