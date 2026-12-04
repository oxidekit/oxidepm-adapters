use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::{parse_advertisement, ParseError, RefValue, Snapshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Added,
    Deleted,
    Moved,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    name: String,
    pub before: Option<RefValue>,
    pub after: Option<RefValue>,
    kind: Change,
}

impl Finding {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn kind(&self) -> Change {
        self.kind
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Observation(u64);

#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    Unavailable,
    Stale,
    Initial(Observation),
    Current,
    Changes(Observation, Vec<Finding>),
}

struct Pending {
    id: Observation,
    snapshot: Snapshot,
    seen: Duration,
}

/// In-memory observations of one configured source. Supply times from one monotonic clock.
pub struct Observer {
    ttl: Duration,
    accepted: Option<Snapshot>,
    latest: Option<Pending>,
}

impl Observer {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            accepted: None,
            latest: None,
        }
    }

    pub fn accepted(&self) -> Option<&Snapshot> {
        self.accepted.as_ref()
    }

    /// Return whether a fresh, distinct observation was staged.
    pub fn observe(&mut self, bytes: &[u8], now: Duration) -> Result<bool, ParseError> {
        let snapshot = match parse_advertisement(bytes) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.unavailable();
                return Err(error);
            }
        };
        if let Some(latest) = &mut self.latest {
            if latest.snapshot == snapshot && fresh(latest.seen, now, self.ttl) {
                latest.seen = now;
                return Ok(false);
            }
        }
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        self.latest = Some(Pending {
            id: Observation(id),
            snapshot,
            seen: now,
        });
        Ok(true)
    }

    /// Mark a poll failure without changing the accepted snapshot.
    pub fn unavailable(&mut self) {
        self.latest = None;
    }

    pub fn status(&self, now: Duration) -> Status {
        let Some(latest) = &self.latest else {
            return Status::Unavailable;
        };
        if !fresh(latest.seen, now, self.ttl) {
            return Status::Stale;
        }
        match &self.accepted {
            None => Status::Initial(latest.id),
            Some(accepted) if accepted == &latest.snapshot => Status::Current,
            Some(accepted) => Status::Changes(latest.id, changes(accepted, &latest.snapshot)),
        }
    }

    /// Accept the exact observation presented to the operator, while it is still fresh.
    pub fn accept(&mut self, id: Observation, now: Duration) -> bool {
        let Some(latest) = &self.latest else {
            return false;
        };
        if latest.id != id || !fresh(latest.seen, now, self.ttl) {
            return false;
        }
        self.accepted = Some(latest.snapshot.clone());
        true
    }
}

fn fresh(seen: Duration, now: Duration, ttl: Duration) -> bool {
    now.checked_sub(seen).is_some_and(|age| age < ttl)
}

fn changes(before: &Snapshot, after: &Snapshot) -> Vec<Finding> {
    let keys: BTreeSet<_> = before.refs().keys().chain(after.refs().keys()).collect();
    keys.into_iter()
        .filter_map(|name| {
            let before = before.refs().get(name);
            let after = after.refs().get(name);
            let kind = match (before, after) {
                (None, Some(_)) => Change::Added,
                (Some(_), None) => Change::Deleted,
                (Some(old), Some(new)) if old != new => Change::Moved,
                _ => return None,
            };
            Some(Finding {
                name: name.clone(),
                before: before.cloned(),
                after: after.cloned(),
                kind,
            })
        })
        .collect()
}
