use oxidepm_time::{SignedDuration, Timestamp};

use crate::config::MAX_GATE_LEASE_SECONDS;

use super::{GateError, Ticket};

pub(super) fn validate_duration(seconds: i64) -> Result<(), GateError> {
    if (1..=MAX_GATE_LEASE_SECONDS).contains(&seconds) {
        Ok(())
    } else {
        Err(GateError::state(format!(
            "lease seconds must be in 1..={MAX_GATE_LEASE_SECONDS}"
        )))
    }
}

pub(super) fn deadline(now: Timestamp, seconds: i64) -> Timestamp {
    now.checked_add(SignedDuration::from_secs(seconds))
        .unwrap_or(Timestamp::MAX)
}

pub(super) fn expired(ticket: &Ticket, now: Timestamp) -> bool {
    ticket
        .lease_expires_at
        .is_some_and(|expires| expires <= now)
}

pub(super) fn renew(ticket: &mut Ticket, seconds: i64, now: Timestamp) -> Timestamp {
    let granted = ticket.granted_at.expect("running ticket has a grant time");
    let current = ticket
        .lease_expires_at
        .expect("running ticket has a deadline");
    let cap = deadline(granted, MAX_GATE_LEASE_SECONDS);
    let expires = current.max(deadline(now, seconds).min(cap));
    ticket.lease_expires_at = Some(expires);
    expires
}
