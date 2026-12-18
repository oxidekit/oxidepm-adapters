//! Local state for an approved, time-limited gate freeze override.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, BufReader, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

use oxidepm_core::approval::{payload_digest, valid_id};
use oxidepm_core::fsutil::write_atomic;
use oxidepm_time::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::Env;
use crate::approvals::ApprovalSubject;
use crate::floors::Status;

pub const KIND: &str = "guard.freeze_override";
pub const TTL_SECONDS: u64 = 600;

const STATE_FILE: &str = "overrides.json";
const SCHEMA_VERSION: u32 = 1;
const MAX_STATE_BYTES: u64 = 128 * 1024;

#[derive(Clone, Copy)]
pub struct OverrideTime {
    pub wall: Timestamp,
    pub monotonic: Instant,
}

impl OverrideTime {
    pub fn now() -> Self {
        Self {
            wall: Timestamp::now(),
            monotonic: Instant::now(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct OverrideRequest {
    minutes: u32,
    requested_at: Timestamp,
}

impl OverrideRequest {
    pub fn new(minutes: u32, requested_at: Timestamp) -> Result<Self, &'static str> {
        if !Self::valid_minutes(minutes) {
            return Err("Override minutes must be between 1 and 60.");
        }
        Ok(Self {
            minutes,
            requested_at,
        })
    }

    fn valid_minutes(minutes: u32) -> bool {
        (1..=60).contains(&minutes)
    }

    pub fn binding(&self) -> ApprovalSubject {
        #[derive(Serialize)]
        struct Payload {
            kind: &'static str,
            minutes: u32,
            requested_at: Timestamp,
        }

        let payload = serde_json::to_string(&Payload {
            kind: KIND,
            minutes: self.minutes,
            requested_at: self.requested_at,
        })
        .expect("override request serializes");
        ApprovalSubject::new(
            KIND,
            &format!("gate freeze override for {} min", self.minutes),
            Some(payload_digest(&payload)),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PendingOverride {
    #[serde(flatten)]
    pub request: OverrideRequest,
    pub expires_at: Timestamp,
    #[serde(default)]
    pub decision_seen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ActiveOverride {
    pub approval_id: String,
    minutes: u32,
    started_at: Timestamp,
}

impl ActiveOverride {
    pub fn expires_at(&self) -> Timestamp {
        self.started_at
            .checked_add(SignedDuration::from_mins(i64::from(self.minutes)))
            .unwrap_or(self.started_at)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Persisted {
    schema_version: u32,
    pending: BTreeMap<String, PendingOverride>,
    active: Option<ActiveOverride>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overrides {
    persisted: Persisted,
    deadline: Option<Instant>,
}

impl Default for Overrides {
    fn default() -> Self {
        Self {
            persisted: Persisted {
                schema_version: SCHEMA_VERSION,
                pending: BTreeMap::new(),
                active: None,
            },
            deadline: None,
        }
    }
}

impl Overrides {
    pub fn read(dir: &Path, now: OverrideTime) -> Self {
        match Self::read_file(dir, now) {
            Ok(state) => state,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                eprintln!("guard: ignoring {STATE_FILE}: {error}");
                Self::default()
            }
        }
    }

    fn read_file(dir: &Path, now: OverrideTime) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(STATE_FILE))?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.permissions().mode() & 0o077 != 0
            || metadata.len() > MAX_STATE_BYTES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid override state file",
            ));
        }
        let persisted: Persisted =
            serde_json::from_reader(BufReader::new(file.take(MAX_STATE_BYTES + 1)))?;
        if persisted.schema_version != SCHEMA_VERSION
            || persisted.pending.iter().any(|(id, pending)| {
                !valid_id(id) || !OverrideRequest::valid_minutes(pending.request.minutes)
            })
            || persisted.active.as_ref().is_some_and(|active| {
                !valid_id(&active.approval_id) || !OverrideRequest::valid_minutes(active.minutes)
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid override state",
            ));
        }
        let deadline = persisted.active.as_ref().and_then(|active| {
            if now.wall < active.started_at {
                return None;
            }
            let remaining = Duration::try_from(active.expires_at() - now.wall).ok()?;
            now.monotonic.checked_add(remaining)
        });
        Ok(Self {
            persisted,
            deadline,
        })
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&self.persisted)?;
        bytes.push(b'\n');
        write_atomic(&dir.join(STATE_FILE), &bytes, true)
    }

    pub fn pending(&self, id: &str) -> Option<&PendingOverride> {
        self.persisted.pending.get(id)
    }

    pub fn remember(&mut self, id: String, pending: PendingOverride, now: OverrideTime) {
        self.expire(now);
        self.persisted.pending.insert(id, pending);
    }

    pub fn mark_decision_seen(&mut self, id: &str) {
        if let Some(pending) = self.persisted.pending.get_mut(id) {
            pending.decision_seen = true;
        }
    }

    /// Record a request after its matching approval has been consumed.
    pub fn activate(
        &mut self,
        id: String,
        request: &OverrideRequest,
        now: OverrideTime,
    ) -> ActiveOverride {
        let active = ActiveOverride {
            approval_id: id,
            minutes: request.minutes,
            started_at: now.wall,
        };
        self.persisted.pending.remove(&active.approval_id);
        self.deadline = now.monotonic.checked_add(
            Duration::try_from(SignedDuration::from_mins(i64::from(active.minutes)))
                .expect("valid override minutes"),
        );
        self.persisted.active = Some(active.clone());
        active
    }

    pub fn active(&self, now: OverrideTime) -> Option<&ActiveOverride> {
        self.persisted.active.as_ref().filter(|active| {
            now.wall >= active.started_at
                && now.wall < active.expires_at()
                && self
                    .deadline
                    .is_some_and(|deadline| now.monotonic < deadline)
        })
    }

    pub fn clear(&mut self) -> bool {
        self.deadline = None;
        self.persisted.active.take().is_some()
    }

    pub fn expire(&mut self, now: OverrideTime) -> bool {
        let count = self.persisted.pending.len();
        self.persisted
            .pending
            .retain(|_, entry| entry.expires_at > now.wall);
        (self.active(now).is_none() && self.clear()) || self.persisted.pending.len() != count
    }

    pub fn gate_env<'a>(&self, mut env: Env<'a>, status: &'a Status, now: OverrideTime) -> Env<'a> {
        if env.frozen {
            if let Some(slots) = self.active_slots(status, now) {
                env.frozen = false;
                env.slots = slots;
            }
        }
        env
    }

    pub fn active_slots<'a>(
        &self,
        status: &'a Status,
        now: OverrideTime,
    ) -> Option<&'a BTreeMap<String, u32>> {
        self.active(now)?;
        status.freeze_override_slots()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::Config;
    use crate::floors::{Evaluator, GuardLevel, Snapshot};
    use crate::gate::Yields;
    use crate::sample::{MetricValue, Reading};
    use crate::{Clock, Sample};

    const ID: &str = "apr_0123456789abcdef0123456789abcdef";

    struct At(Instant);

    impl Clock for At {
        fn now(&self) -> Instant {
            self.0
        }
    }

    #[test]
    fn an_override_expires_on_either_clock_and_never_extends_on_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = Overrides::default();
        let now = OverrideTime::now();
        let request = OverrideRequest::new(1, now.wall).unwrap();
        state.activate(ID.to_owned(), &request, now);
        assert!(state.active(now).is_some());
        state.save(dir.path()).unwrap();

        let before = OverrideTime {
            wall: now.wall + SignedDuration::from_secs(59),
            monotonic: now.monotonic + Duration::from_secs(59),
        };
        let until = OverrideTime {
            wall: now.wall + SignedDuration::from_mins(1),
            monotonic: now.monotonic + Duration::from_secs(60),
        };
        assert!(state.active(before).is_some());
        assert!(state.active(until).is_none());
        assert!(state
            .active(OverrideTime {
                wall: before.wall,
                ..until
            })
            .is_none());
        assert!(state
            .active(OverrideTime {
                monotonic: before.monotonic,
                ..until
            })
            .is_none());

        let restored = Overrides::read(dir.path(), before);
        assert!(restored.active(before).is_some());
        assert!(restored.active(until).is_none());
        let mut expired = Overrides::read(dir.path(), until);
        assert!(expired.expire(until));
        expired.save(dir.path()).unwrap();
        assert!(Overrides::read(dir.path(), before).active(before).is_none());
    }

    #[test]
    fn override_capacity_keeps_metric_caps_until_the_deadline() {
        let config = Config::parse(
            r#"
            minimum_dwell_seconds = 1
            [floors.thresholds.load_1m]
            warn_enter = 8
            warn_exit = 6
            freeze_enter = 10
            freeze_exit = 9
            [slot_rules.build]
            min_slots = 0
            max_slots = 4
            throttle_slots = 2
            [slot_rules.build.metrics.load]
            metric = "load_1m"
            enter = 11
            exit = 10
            slots = 1
            "#,
        )
        .unwrap();
        let now = OverrideTime::now();
        let clock = At(now.monotonic);
        let mut evaluator = Evaluator::new(&config, Snapshot::default(), &clock).unwrap();
        let sample = Sample::from([("load_1m".into(), Reading::Value(MetricValue::Scalar(12.0)))]);
        evaluator.refresh_readings(&clock, Some(&sample));
        evaluator.refresh_readings(&At(clock.0 + Duration::from_secs(1)), Some(&sample));
        let status = evaluator.status();
        assert_eq!(status.state, GuardLevel::Freeze);
        let yields = Yields::default();
        let caps = yields.project_caps();
        let env = || Env {
            slots: &status.slots,
            project_caps: &caps,
            frozen: true,
            hold_reason: &|_| None,
            lane_hold_reason: &|_| None,
        };
        let mut state = Overrides::default();
        let request = OverrideRequest::new(1, now.wall).unwrap();
        state.activate(ID.to_owned(), &request, now);
        let during = state.gate_env(env(), &status, now);
        assert!(!during.frozen);
        assert_eq!(during.slots["build"], 1);
        let deadline = OverrideTime {
            wall: now.wall + SignedDuration::from_mins(1),
            monotonic: now.monotonic + Duration::from_secs(60),
        };
        let ended = state.gate_env(env(), &status, deadline);
        assert!(ended.frozen);
        assert_eq!(ended.slots["build"], 0);
    }
}
