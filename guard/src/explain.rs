use std::collections::BTreeMap;
use std::fmt::Write as _;

use chrono::{DateTime, SecondsFormat, Utc};
use oxidepm_adapter_guard::gate::{Snapshot, Ticket};
use oxidepm_adapter_guard::holds::HoldRule;

use crate::gate_service::ticket_hold;

pub(crate) fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

pub(crate) fn rule(rule: &HoldRule) -> String {
    let tag = &rule.tag;
    let end = if rule.is_usage_owned() {
        "Ends on expiry, when the usage meter falls below its release threshold, or when the reading becomes stale.".to_owned()
    } else {
        format!("Ends on expiry or with oxidepm guard hold lift {tag}.")
    };
    format!(
        "Hold rule for tag {tag}, owner class {}, expires {}.\n{}\n{end}\n",
        rule.owner.class,
        timestamp(rule.expires_at),
        rule.reason
    )
}

pub(crate) fn tag(holds: &[HoldRule], tag: &str) -> Result<String, String> {
    let text: String = holds
        .iter()
        .filter(|hold| hold.tag == tag)
        .map(rule)
        .collect();
    if text.is_empty() {
        return Err(format!(
            "E_GUARD_TAG_NOT_FOUND: no active hold for tag {tag:?}"
        ));
    }
    Ok(text)
}

pub(crate) fn ticket(
    id: &str,
    snapshot: Snapshot<'_>,
    slots: Option<&BTreeMap<String, u32>>,
    holds: &[HoldRule],
) -> Result<String, String> {
    if let Some((index, entry)) = snapshot
        .queued
        .iter()
        .enumerate()
        .find(|(_, entry)| entry.ticket.id == id)
    {
        let ticket = &entry.ticket;
        let pool = &ticket.class;
        let limit = slots
            .and_then(|slots| slots.get(pool))
            .copied()
            .unwrap_or(0);
        let free = snapshot
            .running
            .iter()
            .filter(|entry| entry.class == *pool)
            .fold(limit, |free, entry| free.saturating_sub(entry.weight));
        let reason = entry.reason.as_deref().unwrap_or("waiting_for_slots");
        let slot_word = if free == 1 { "slot" } else { "slots" };
        let mut text = format!(
            "Ticket {id} is queued in {pool}, queue position {}.\n{free} {slot_word} free in {pool}.\n",
            index + 1
        );
        if let Some(detail) = reason.strip_prefix("held: ") {
            text.push_str("The ticket is held.\n");
            if let Some(hold) = ticket_hold(holds, ticket).filter(|hold| hold.reason == detail) {
                text.push_str(&rule(hold));
            } else {
                let _ = writeln!(text, "{detail}\nGuard rechecks when the hold changes.");
            }
        } else {
            let end = wait_end(ticket, reason, snapshot.running);
            let _ = writeln!(text, "Blocked by {reason}.\n{end}");
        }
        return Ok(text);
    }

    if let Some(ticket) = snapshot.running.iter().find(|ticket| ticket.id == id) {
        let expires = ticket
            .lease_expires_at
            .expect("running ticket has a deadline");
        return Ok(format!(
            "Ticket {id} is running in {}. Its lease expires {}.\n",
            ticket.class,
            timestamp(expires)
        ));
    }

    Err(format!("E_GUARD_TICKET_NOT_FOUND: no active ticket {id:?}"))
}

fn wait_end(ticket: &Ticket, reason: &str, running: &[Ticket]) -> String {
    match reason {
        "retry_backoff" => ticket.not_before.map_or_else(
            || "Guard rechecks when the backoff ends.".into(),
            |deadline| format!("The ticket is eligible again at {}.", timestamp(deadline)),
        ),
        "machine_frozen" => "Guard rechecks when the machine freeze clears or an approved override permits grants.".into(),
        "pool_unavailable" => "The ticket needs its pool to be configured again.".into(),
        "weight_above_pool_ceiling" => format!("The pool ceiling must allow {} slots, or the ticket can be resubmitted at a lower weight.", ticket.weight),
        "waiting_for_slots" => {
            let unit = if ticket.weight == 1 { "slot" } else { "slots" };
            format!(
                "The ticket needs {} {unit} after earlier eligible work has been scheduled.",
                ticket.weight
            )
        }
        reason if reason.starts_with("disk_soft_floor_") || reason.starts_with("disk_hard_floor_") => {
            "Guard rechecks when disk space recovers past the configured release threshold.".into()
        }
        reason if reason.starts_with("yield_for_") => {
            "Guard rechecks when the yield ends or enough capacity opens under its project cap.".into()
        }
        reason if reason.starts_with("mutex_") => {
            if let Some(holder) = running
                .iter()
                .find(|holder| ticket.mutex.is_some() && holder.mutex == ticket.mutex)
            {
                format!("The mutex becomes free when ticket {} releases it or its lease expires.", holder.id)
            } else {
                "Guard rechecks when the mutex is free.".into()
            }
        }
        _ => "Guard rechecks when admission conditions change.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidepm_adapter_proto::messages::ActorView;

    fn at(secs: i64, nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, nanos).unwrap()
    }

    #[test]
    fn explain_timestamp_pins_auto_si_z() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        for (nanos, want) in [
            (0, "2026-12-10T12:34:56Z"),
            (120_000_000, "2026-12-10T12:34:56.120Z"),
            (123_400_000, "2026-12-10T12:34:56.123400Z"),
            (123_456_780, "2026-12-10T12:34:56.123456780Z"),
            (123_456_789, "2026-12-10T12:34:56.123456789Z"),
        ] {
            let ts = at(BASE, nanos);
            assert_eq!(timestamp(ts), want, "nanos={nanos}");
            let hold = HoldRule {
                tag: "build".into(),
                reason: "maint".into(),
                owner: ActorView {
                    class: "human".into(),
                    label: "ops".into(),
                },
                expires_at: ts,
            };
            assert!(
                rule(&hold).contains(&format!("expires {want}.\n")),
                "nanos={nanos}"
            );
        }
    }
}
