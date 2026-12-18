//! A read-only snapshot of Guard's state for programs that cannot call a verb.
//!
//! Guard writes `status.v1.json` into its state directory. The same structure is
//! returned under `public` by `oxidepm guard status --json`, so every consumer
//! reads one schema. It omits app names, hold and yield owners, job labels and job log paths.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use oxidepm_core::fsutil::write_atomic;
use serde::{Deserialize, Serialize};

use crate::floors::{GuardLevel, Level, Status};
use crate::gate::{Snapshot, Until, Yield};
use crate::holds::HoldRule;
use crate::ledger::cache::Accuracy;
use crate::ledger::forecast::Forecast;
use crate::ledger::lane_states::{LaneState, LaneStates};
use crate::ledger::Report as LedgerReport;
use crate::sample::MetricValue;
use crate::space::Reports;
use crate::usage::UsageStatus;

/// File name inside the state directory. A breaking change needs a new name.
pub const FILE_NAME: &str = "status.v1.json";
pub const GATE_FILE_NAME: &str = "gate.status.txt";
/// Version of the layout in [`FILE_NAME`].
pub const SCHEMA_VERSION: u32 = 1;
/// Largest file the reader accepts.
const MAX_BYTES: u64 = 1 << 20;

pub fn sample_max_age_seconds(interval_seconds: u32) -> u64 {
    3 * u64::from(interval_seconds.max(1))
}

/// What a reader may learn about Guard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicStatus {
    pub schema_version: u32,
    /// RFC 3339 UTC time of this snapshot.
    #[serde(with = "rfc3339")]
    pub written_at: DateTime<Utc>,
    /// Guard's sample interval. The file is rewritten at least this often.
    pub interval_seconds: u32,
    /// Older snapshots use three sample intervals when this field is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_seconds: Option<u64>,
    pub state: GuardLevel,
    pub slots: BTreeMap<String, PoolSlots>,
    pub holds: Vec<PublicHold>,
    pub metrics: BTreeMap<String, PublicMetric>,
    #[serde(default)]
    pub gate: PublicGate,
    #[serde(default)]
    pub yields: Vec<PublicYield>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub forecast: BTreeMap<String, Forecast>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<Box<Reports>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub paused_lanes: BTreeMap<String, String>,
    #[serde(default)]
    pub usage: UsageStatus,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ledger: BTreeMap<String, PublicLane>,
    #[serde(default)]
    pub overrides: Option<PublicOverride>,
}

/// The last completed scan and current recorded state of a lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicLane {
    pub allocated_bytes: Option<u64>,
    pub own_bytes: Option<u64>,
    pub accuracy: Option<Accuracy>,
    pub scanned_at: Option<DateTime<Utc>>,
    pub state: PublicLaneState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicLaneState {
    Active,
    Finished,
    Merged,
    Superseded,
    Orphan,
    Unknown,
}

impl From<LaneState> for PublicLaneState {
    fn from(state: LaneState) -> Self {
        match state {
            LaneState::Active => Self::Active,
            LaneState::Finished => Self::Finished,
            LaneState::Merged => Self::Merged,
            LaneState::Superseded => Self::Superseded,
        }
    }
}

/// The active freeze override deadline, without its approval record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicOverride {
    #[serde(with = "rfc3339")]
    pub expires_at: DateTime<Utc>,
}

/// Slot numbers of one pool. `limit` is the number `guard gate` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolSlots {
    pub limit: u32,
    pub in_use: u32,
    pub free: u32,
    pub waiting: u32,
}

/// An active hold rule, without its reason or owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicHold {
    pub tag: String,
    #[serde(with = "rfc3339")]
    pub expires: DateTime<Utc>,
}

/// An active yield, without the actor who started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicYield {
    pub project: String,
    pub slots: u32,
    #[serde(deserialize_with = "read_yield_end")]
    pub until: Until,
    #[serde(with = "rfc3339")]
    pub started_at: DateTime<Utc>,
}

fn read_yield_end<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Until, D::Error> {
    #[derive(Deserialize)]
    struct End {
        at: Option<DateTime<Utc>>,
        done: Option<Done>,
    }

    #[derive(Deserialize)]
    struct Done {
        grace_seconds: u32,
    }

    let end = End::deserialize(input)?;
    match (end.at, end.done) {
        (Some(at), None) => Ok(Until::At(at)),
        (None, Some(Done { grace_seconds })) => Ok(Until::Done { grace_seconds }),
        _ => Err(serde::de::Error::custom("expected one yield end condition")),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicMetric {
    pub value: Option<MetricValue>,
    pub state: Level,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub critical: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicGate {
    pub queue: Vec<PublicWaiter>,
    pub running: Vec<PublicLease>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicWaiter {
    pub ticket: String,
    pub project: String,
    pub class: String,
    pub position: usize,
    pub reason: String,
    pub waited_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicLease {
    pub ticket: String,
    pub project: String,
    pub class: String,
    pub weight: u32,
    #[serde(with = "rfc3339")]
    pub lease_expires: DateTime<Utc>,
}

impl PublicGate {
    pub fn new(snapshot: Snapshot<'_>, now: DateTime<Utc>) -> Self {
        Self {
            queue: snapshot
                .queued
                .iter()
                .enumerate()
                .map(|(index, entry)| PublicWaiter {
                    ticket: entry.ticket.id.clone(),
                    project: entry.ticket.project.clone(),
                    class: entry.ticket.class.clone(),
                    position: index + 1,
                    reason: entry
                        .reason
                        .as_deref()
                        .unwrap_or("waiting_for_slots")
                        .into(),
                    waited_seconds: (now - entry.ticket.created_at).num_seconds().max(0),
                })
                .collect(),
            running: snapshot
                .running
                .iter()
                .map(|ticket| PublicLease {
                    ticket: ticket.id.clone(),
                    project: ticket.project.clone(),
                    class: ticket.class.clone(),
                    weight: ticket.weight,
                    lease_expires: ticket
                        .lease_expires_at
                        .expect("running ticket has a deadline"),
                })
                .collect(),
        }
    }

    pub fn ticket_lines(&self) -> String {
        use std::fmt::Write;

        let mut text = String::new();
        for entry in &self.queue {
            let _ = writeln!(
                text,
                "ticket={} state=queued position={} pool={} reason={} lease_expires=-",
                entry.ticket,
                entry.position,
                entry.class,
                reason_token(&entry.reason)
            );
        }
        for entry in &self.running {
            let _ = writeln!(
                text,
                "ticket={} state=running position=0 pool={} reason=- lease_expires={}",
                entry.ticket,
                entry.class,
                entry
                    .lease_expires
                    .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
            );
        }
        text
    }
}

pub fn reason_token(reason: &str) -> String {
    reason.split_whitespace().collect::<Vec<_>>().join("_")
}

impl PublicStatus {
    pub fn new(
        status: &Status,
        holds: &[HoldRule],
        interval_seconds: u32,
        now: DateTime<Utc>,
    ) -> Self {
        let mut holds: Vec<_> = holds
            .iter()
            .map(|rule| PublicHold {
                tag: rule.tag.clone(),
                expires: rule.expires_at,
            })
            .collect();
        holds.sort_by(|a, b| (a.expires, &a.tag).cmp(&(b.expires, &b.tag)));
        Self {
            schema_version: SCHEMA_VERSION,
            written_at: now,
            interval_seconds,
            max_age_seconds: Some(sample_max_age_seconds(interval_seconds)),
            state: status.state,
            gate: PublicGate::default(),
            yields: Vec::new(),
            forecast: status.forecast.clone(),
            space: (!status.space.is_empty()).then(|| Box::new(status.space.clone())),
            paused_lanes: status.paused_lanes.clone(),
            usage: UsageStatus::default(),
            ledger: BTreeMap::new(),
            overrides: None,
            slots: status
                .slots
                .iter()
                .map(|(pool, limit)| {
                    let slots = PoolSlots {
                        limit: *limit,
                        in_use: 0,
                        free: *limit,
                        waiting: 0,
                    };
                    (pool.clone(), slots)
                })
                .collect(),
            holds,
            metrics: status
                .metrics
                .iter()
                .map(|(name, metric)| {
                    let metric = PublicMetric {
                        value: metric.value,
                        state: metric.level,
                        critical: metric.critical,
                    };
                    (name.clone(), metric)
                })
                .collect(),
        }
    }

    pub fn with_usage(mut self, usage: UsageStatus) -> Self {
        self.usage = usage;
        self
    }

    pub fn with_gate(mut self, gate: PublicGate) -> Self {
        for entry in &gate.queue {
            if let Some(pool) = self.slots.get_mut(&entry.class) {
                pool.waiting = pool.waiting.saturating_add(1);
            }
        }
        for entry in &gate.running {
            if let Some(pool) = self.slots.get_mut(&entry.class) {
                pool.in_use = pool.in_use.saturating_add(entry.weight);
                pool.free = pool.limit.saturating_sub(pool.in_use);
            }
        }
        self.gate = gate;
        self
    }

    pub fn with_yields(mut self, yields: &[Yield]) -> Self {
        self.yields = yields
            .iter()
            .map(|rule| PublicYield {
                project: rule.project.clone(),
                slots: rule.slots,
                until: rule.until,
                started_at: rule.started_at,
            })
            .collect();
        self
    }

    pub fn with_ledger(mut self, report: &LedgerReport, states: &LaneStates) -> Self {
        self.ledger = report
            .lanes
            .iter()
            .map(|(name, lane)| {
                let figure = lane.figure.as_ref();
                let state = if lane.orphan {
                    PublicLaneState::Orphan
                } else {
                    states
                        .lanes
                        .get(name)
                        .map_or(PublicLaneState::Unknown, |record| record.state.into())
                };
                let summary = PublicLane {
                    allocated_bytes: figure.map(|figure| figure.allocated_bytes),
                    own_bytes: figure.and_then(|figure| figure.own_bytes),
                    accuracy: figure.map(|figure| figure.accuracy),
                    scanned_at: figure.map(|figure| figure.scanned_at),
                    state,
                };
                (name.clone(), summary)
            })
            .collect();
        self
    }

    /// Compare snapshots without counting elapsed time as a change.
    pub fn same_content(&self, other: &Self) -> bool {
        let mut other = other.clone();
        other.written_at = self.written_at;
        for (label, meter) in &mut other.usage.meters {
            if let Some(previous) = self.usage.meters.get(label) {
                meter.age_seconds = previous.age_seconds;
            }
        }
        *self == other
    }
}

/// Writes the snapshot when it changed, and at least once per interval.
pub struct Publisher {
    path: PathBuf,
    gate_path: PathBuf,
    interval: Duration,
    min_gap: Duration,
    last: Option<(Instant, PublicStatus)>,
}

impl Publisher {
    /// `min_gap` is the shortest time between two writes. Guard uses one second.
    pub fn new(state_dir: &Path, interval_seconds: u32, min_gap: Duration) -> Self {
        Self {
            path: state_dir.join(FILE_NAME),
            gate_path: state_dir.join(GATE_FILE_NAME),
            interval: Duration::from_secs(u64::from(interval_seconds)),
            min_gap,
            last: None,
        }
    }

    /// Replace the file when the content changed or the interval has passed.
    /// Returns whether a file was written. This may block on disk.
    pub fn publish(&mut self, status: PublicStatus, now: Instant) -> io::Result<bool> {
        if let Some((at, previous)) = &self.last {
            let gap = now.saturating_duration_since(*at);
            if gap < self.min_gap || (previous.same_content(&status) && gap < self.interval) {
                return Ok(false);
            }
        }
        self.publish_now(status, now)?;
        Ok(true)
    }

    /// Publish a gate change immediately, even within the usual sample write interval.
    pub fn publish_now(&mut self, status: PublicStatus, now: Instant) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&status)?;
        bytes.push(b'\n');
        write_atomic(&self.path, &bytes, true)?;
        write_atomic(
            &self.gate_path,
            status.gate.ticket_lines().as_bytes(),
            false,
        )?;
        self.last = Some((now, status));
        Ok(())
    }
}

/// What [`read`] found.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "keep returning the decoded status snapshot by value"
)]
pub enum Reading {
    /// Written within the snapshot's maximum age.
    Fresh(PublicStatus),
    /// Older than three sample intervals.
    Stale {
        age: Duration,
    },
    Missing,
    /// Unreadable, not JSON, an unknown schema version, or dated in the future.
    Invalid(String),
}

/// Read the snapshot at `path`, judging its age against `now`.
/// Stale, missing and invalid all mean the numbers are unknown.
pub fn read(path: &Path, now: DateTime<Utc>) -> Reading {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Reading::Missing,
        Err(error) => return Reading::Invalid(error.to_string()),
    };
    match file.metadata() {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_BYTES => {}
        Ok(_) => return Reading::Invalid("not a regular file of reasonable size".into()),
        Err(error) => return Reading::Invalid(error.to_string()),
    }
    let mut bytes = Vec::new();
    if let Err(error) = file.take(MAX_BYTES).read_to_end(&mut bytes) {
        return Reading::Invalid(error.to_string());
    }
    let status: PublicStatus = match serde_json::from_slice(&bytes) {
        Ok(status) => status,
        Err(error) => return Reading::Invalid(error.to_string()),
    };
    if status.schema_version != SCHEMA_VERSION {
        return Reading::Invalid(format!(
            "unsupported schema version {}",
            status.schema_version
        ));
    }
    let interval = Duration::from_secs(u64::from(status.interval_seconds.max(1)));
    let age = match (now - status.written_at).to_std() {
        Ok(age) => age,
        Err(_) if status.written_at - now <= chrono::TimeDelta::from_std(interval).unwrap() => {
            Duration::ZERO
        }
        Err(_) => return Reading::Invalid("written in the future".into()),
    };
    let max_age = status
        .max_age_seconds
        .unwrap_or_else(|| sample_max_age_seconds(status.interval_seconds));
    if age <= Duration::from_secs(max_age) {
        Reading::Fresh(status)
    } else {
        Reading::Stale { age }
    }
}

mod rfc3339 {
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(time: &DateTime<Utc>, out: S) -> Result<S::Ok, S::Error> {
        out.serialize_str(&time.to_rfc3339_opts(SecondsFormat::AutoSi, true))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<DateTime<Utc>, D::Error> {
        let text = String::deserialize(input)?;
        DateTime::parse_from_rfc3339(&text)
            .map(|time| time.to_utc())
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn status(limit: u32) -> PublicStatus {
        PublicStatus {
            schema_version: SCHEMA_VERSION,
            written_at: "2030-01-01T00:00:00Z".parse().unwrap(),
            interval_seconds: 10,
            max_age_seconds: Some(30),
            state: GuardLevel::Ok,
            gate: PublicGate::default(),
            yields: Vec::new(),
            forecast: BTreeMap::new(),
            space: None,
            paused_lanes: BTreeMap::new(),
            usage: UsageStatus::default(),
            ledger: BTreeMap::new(),
            overrides: None,
            slots: BTreeMap::from([(
                "build".to_owned(),
                PoolSlots {
                    limit,
                    in_use: 0,
                    free: limit,
                    waiting: 0,
                },
            )]),
            holds: Vec::new(),
            metrics: BTreeMap::new(),
        }
    }

    #[test]
    fn writes_a_private_file_and_reads_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut publisher = Publisher::new(dir.path(), 10, Duration::ZERO);
        let first = status(4);
        assert!(publisher.publish(first.clone(), Instant::now()).unwrap());
        let path = dir.path().join(FILE_NAME);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(read(&path, first.written_at), Reading::Fresh(first));
    }

    #[test]
    fn writes_on_change_and_once_per_interval_but_not_more_often() {
        let dir = tempfile::tempdir().unwrap();
        let mut publisher = Publisher::new(dir.path(), 10, Duration::from_secs(1));
        let start = Instant::now();
        let second = Duration::from_secs(1);
        assert!(publisher.publish(status(4), start).unwrap());
        // Same content, inside the interval: nothing to write.
        assert!(!publisher.publish(status(4), start + second * 5).unwrap());
        // New content inside the minimum gap waits.
        assert!(!publisher.publish(status(3), start + second / 2).unwrap());
        // New content after the gap is written at once.
        assert!(publisher.publish(status(3), start + second * 2).unwrap());
        // Unchanged content is repeated once the interval has passed.
        assert!(!publisher.publish(status(3), start + second * 11).unwrap());
        assert!(publisher.publish(status(3), start + second * 12).unwrap());
        // The write time alone is not a change.
        let mut later = status(3);
        later.written_at += TimeDelta::seconds(5);
        assert!(status(3).same_content(&later));
    }

    #[test]
    fn age_decides_between_fresh_and_stale() {
        let dir = tempfile::tempdir().unwrap();
        let mut publisher = Publisher::new(dir.path(), 10, Duration::ZERO);
        let written = status(4);
        publisher.publish(written.clone(), Instant::now()).unwrap();
        let path = dir.path().join(FILE_NAME);
        let at = |seconds| written.written_at + TimeDelta::seconds(seconds);
        assert!(matches!(read(&path, at(30)), Reading::Fresh(_)));
        assert_eq!(
            read(&path, at(31)),
            Reading::Stale {
                age: Duration::from_secs(31)
            }
        );
        // A clock a little behind the writer's is not stale.
        assert!(matches!(read(&path, at(-5)), Reading::Fresh(_)));
        assert!(matches!(read(&path, at(-11)), Reading::Invalid(_)));
    }

    #[test]
    fn a_missing_or_damaged_file_is_reported_not_raised() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let now = Utc::now();
        assert_eq!(read(&path, now), Reading::Missing);
        for bytes in [
            &b""[..],
            b"{",
            b"[]",
            b"{\"schema_version\":1}",
            b"\xff\xfe",
        ] {
            fs::write(&path, bytes).unwrap();
            assert!(matches!(read(&path, now), Reading::Invalid(_)), "{bytes:?}");
        }
        let mut other = status(4);
        other.schema_version = 2;
        fs::write(&path, serde_json::to_vec(&other).unwrap()).unwrap();
        assert!(matches!(read(&path, other.written_at), Reading::Invalid(_)));
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(matches!(read(&path, now), Reading::Invalid(_)));
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let mut value = serde_json::to_value(status(4)).unwrap();
        value["added_later"] = serde_json::json!({"anything": [1, 2]});
        value["slots"]["build"]["extra"] = serde_json::json!(true);
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(read(&path, status(4).written_at), Reading::Fresh(status(4)));
    }

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn at(secs: i64, nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, nanos).unwrap()
    }

    fn parts(time: DateTime<Utc>) -> (i64, u32) {
        (time.timestamp(), time.timestamp_subsec_nanos())
    }

    #[test]
    fn public_status_rfc3339_pins_auto_si_z_and_strict_parse() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        for (nanos, want) in [
            (0, "2026-12-10T12:34:56Z"),
            (120_000_000, "2026-12-10T12:34:56.120Z"),
            (123_400_000, "2026-12-10T12:34:56.123400Z"),
            (123_456_780, "2026-12-10T12:34:56.123456780Z"),
            (123_456_789, "2026-12-10T12:34:56.123456789Z"),
        ] {
            let ts = at(BASE, nanos);
            let mut s = status(4);
            s.written_at = ts;
            s.overrides = Some(PublicOverride { expires_at: ts });
            s.holds.push(PublicHold {
                tag: "build".into(),
                expires: ts,
            });
            s.yields.push(PublicYield {
                project: "proj".into(),
                slots: 2,
                until: Until::At(ts),
                started_at: ts,
            });
            s.gate.running.push(PublicLease {
                ticket: "t1".into(),
                project: "proj".into(),
                class: "build".into(),
                weight: 1,
                lease_expires: ts,
            });
            let val = serde_json::to_value(&s).unwrap();
            assert_eq!(val["written_at"], want, "nanos={nanos}");
            assert_eq!(val["overrides"]["expires_at"], want, "nanos={nanos}");
            assert_eq!(val["holds"][0]["expires"], want, "nanos={nanos}");
            assert_eq!(val["yields"][0]["started_at"], want, "nanos={nanos}");
            assert_eq!(val["yields"][0]["until"]["at"], want, "nanos={nanos}");
            assert_eq!(
                val["gate"]["running"][0]["lease_expires"], want,
                "nanos={nanos}"
            );
            assert!(
                s.gate
                    .ticket_lines()
                    .contains(&format!("lease_expires={want}\n")),
                "nanos={nanos} lines={}",
                s.gate.ticket_lines()
            );
        }

        // The publish `rfc3339` serde module must stay strict, not relaxed.
        cases::check_timestamp_reader(cases::Profile::Strict, |text| {
            let parsed: PublicOverride =
                serde_json::from_value(serde_json::json!({ "expires_at": text })).ok()?;
            Some(parts(parsed.expires_at))
        });
    }
}
