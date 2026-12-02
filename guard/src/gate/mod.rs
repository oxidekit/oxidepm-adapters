//! Build admission for callers that request a turn before starting work.

mod fairness;
mod joblog;
mod lease;
pub mod override_mode;
mod queue;
mod retry;
mod yield_mode;

pub use joblog::JobLog;
pub use queue::{Gate, QueuedTicket, Snapshot};
pub use retry::RetryRelease;
pub use yield_mode::{ProjectCaps, Until, Yield, Yields, DONE_GRACE_SECONDS};

use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, Utc};
use rustix::io::retry_on_intr;
use rustix::rand::{getrandom, GetRandomFlags};
use serde::{Deserialize, Serialize};

use crate::config::RetryConfig;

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
    /// The first ticket ID stays with a job that has a retry policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default = "first_attempt")]
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry: Option<RetryConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier_logs: Vec<Option<String>>,
}

fn first_attempt() -> u32 {
    1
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
    RetryBackoff,
    RetryCap,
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
    pub retry: Option<String>,
    pub mutex: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submitted {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Granted(Ticket),
    /// Finished attempt to append to the job log.
    Finished(Ticket),
    QueueReasonChanged {
        id: String,
        reason: Option<String>,
    },
}

/// Current machine limits and admission rules, supplied by the caller.
pub struct Env<'a> {
    pub slots: &'a BTreeMap<String, u32>,
    pub project_caps: &'a ProjectCaps<'a>,
    pub frozen: bool,
    pub hold_reason: &'a dyn Fn(&Ticket) -> Option<String>,
    pub lane_hold_reason: &'a dyn Fn(&str) -> Option<&'a str>,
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

fn random_u32() -> Result<u32, GateError> {
    let mut random = [0; 4];
    // Linux fills small requests from the initialized random source in one call.
    let count = retry_on_intr(|| getrandom(&mut random, GetRandomFlags::empty()))
        .map_err(|error| GateError::state(format!("could not get random bytes: {error}")))?;
    if count != random.len() {
        return Err(GateError::state("could not get random bytes"));
    }
    Ok(u32::from_be_bytes(random))
}
