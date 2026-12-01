//! Build admission for callers that request a turn before starting work.

mod fairness;
mod joblog;
mod lease;
mod queue;

pub use joblog::JobLog;
pub use queue::{Gate, QueuedTicket, Snapshot};

use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A queue entry and its lifecycle timestamps. Add new persisted fields with serde defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub id: String,
    pub seq: u64,
    pub project: String,
    pub class: String,
    pub weight: u32,
    pub tags: Vec<String>,
    pub lane: Option<String>,
    pub label: String,
    pub log_path: Option<String>,
    pub created_at: DateTime<Utc>,
    pub state: TicketState,
    pub granted_at: Option<DateTime<Utc>>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub exit_code: Option<i32>,
    pub outcome: Option<Outcome>,
    /// Per-ticket lease override, persisted while the ticket waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_seconds: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketState {
    Queued,
    Running,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Done,
    Failed,
    LeaseExpired,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct Request {
    pub project: String,
    pub class: String,
    pub weight: u32,
    pub tags: Vec<String>,
    pub lane: Option<String>,
    pub label: String,
    pub log_path: Option<String>,
    pub lease_seconds: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submitted {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Granted(Ticket),
    /// Terminal record to append to the job log.
    Finished(Ticket),
    QueueReasonChanged {
        id: String,
        reason: Option<String>,
    },
}

/// Current machine limits and hold rules, supplied by the caller.
pub struct Env<'a> {
    pub slots: &'a BTreeMap<String, u32>,
    pub frozen: bool,
    pub hold_reason: &'a dyn Fn(&Ticket) -> Option<String>,
}

#[derive(Debug)]
pub struct GateError {
    code: &'static str,
    detail: String,
}

impl GateError {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    fn state(detail: impl Into<String>) -> Self {
        Self::new("E_GUARD_GATE_STATE", detail)
    }

    fn unknown() -> Self {
        Self::new("E_GUARD_GATE_UNKNOWN", "unknown ticket")
    }
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for GateError {}
