use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use oxidepm_time::{SignedDuration, Timestamp};
use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_core::{fsutil::write_atomic, validate::check_tag};
use serde::{Deserialize, Serialize};

use super::Gate;

const STATE_FILE: &str = "yield.json";
const SCHEMA_VERSION: u32 = 1;
const DEFAULT_DURATION: SignedDuration = SignedDuration::from_hours(4);
const MAX_DURATION: SignedDuration = SignedDuration::from_hours(24);
const NO_TICKET_TIMEOUT: SignedDuration = SignedDuration::from_mins(10);
pub const DONE_GRACE_SECONDS: u32 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Until {
    Done { grace_seconds: u32 },
    At(Timestamp),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Yield {
    pub project: String,
    pub slots: u32,
    pub until: Until,
    pub started_at: Timestamp,
    pub owner: ActorView,
}

impl Yield {
    pub fn new(
        project: String,
        slots: u32,
        until: Option<Until>,
        started_at: Timestamp,
        owner: ActorView,
    ) -> Result<Self, String> {
        let until = until.unwrap_or_else(|| {
            Until::At(
                started_at
                    .checked_add(DEFAULT_DURATION)
                    .unwrap_or(Timestamp::MAX),
            )
        });
        let rule = Self {
            project,
            slots,
            until,
            started_at,
            owner,
        };
        rule.validate()?;
        Ok(rule)
    }

    fn validate(&self) -> Result<(), String> {
        if self.owner.class != "human" {
            return Err("only a person may use Guard yield mode".into());
        }
        check_tag(&self.project).map_err(|error| format!("invalid yield project: {error}"))?;
        match self.until {
            Until::At(until) if until <= self.started_at => {
                Err("yield expiry must be in the future".into())
            }
            Until::At(until) if until - self.started_at > MAX_DURATION => {
                Err("yield expiry must be within 24 hours".into())
            }
            Until::Done { grace_seconds } if grace_seconds != DONE_GRACE_SECONDS => {
                Err("invalid yield grace period".into())
            }
            _ => Ok(()),
        }
    }

    fn end_reason(&self, gate: &Gate, now: Timestamp) -> Option<&'static str> {
        match self.until {
            Until::At(until) => (now >= until).then_some("the deadline passed"),
            Until::Done { grace_seconds } => {
                let snapshot = gate.snapshot();
                let last_deadline = snapshot
                    .running
                    .iter()
                    .filter(|ticket| ticket.project == self.project)
                    .filter_map(|ticket| ticket.lease_expires_at)
                    .max();
                if last_deadline.is_none_or(|deadline| deadline <= now)
                    && !snapshot
                        .queued
                        .iter()
                        .any(|entry| entry.ticket.project == self.project)
                {
                    // A lease can expire while Guard is offline. Count grace from its deadline.
                    let idle_since = gate
                        .yield_idle_since(&self.project)
                        .max(last_deadline)
                        .filter(|&when| when >= self.started_at);
                    if let Some(when) = idle_since {
                        if now - when >= SignedDuration::from_secs(i64::from(grace_seconds)) {
                            return Some("the project finished its tickets");
                        }
                    } else if now - self.started_at >= NO_TICKET_TIMEOUT {
                        return Some("no ticket arrived within 10 minutes");
                    }
                }
                (now - self.started_at >= MAX_DURATION).then_some("the 24-hour limit passed")
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Yields(Vec<Yield>);

#[derive(Deserialize, Serialize)]
struct Persisted<T> {
    schema_version: u32,
    yields: T,
}

impl Yields {
    /// Read without modifying the state directory, including for previews.
    pub fn read(state_dir: &Path) -> Self {
        Self::read_state(state_dir, false)
    }

    /// Read committed yields and set damaged state aside while holding the writer lock.
    pub fn load(state_dir: &Path) -> Self {
        Self::read_state(state_dir, true)
    }

    fn read_state(state_dir: &Path, repair: bool) -> Self {
        let path = state_dir.join(STATE_FILE);
        match Self::read_file(&path) {
            Ok(yields) => yields,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                eprintln!("guard: ignoring {STATE_FILE}: {error}");
                if repair {
                    if let Err(error) = fs::rename(&path, state_dir.join("yield.json.bad")) {
                        eprintln!("guard: could not move {STATE_FILE} to yield.json.bad: {error}");
                    }
                }
                Self::default()
            }
        }
    }

    fn read_file(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "yield state must be a regular file with owner-only permissions",
            ));
        }
        let persisted: Persisted<Vec<Yield>> = serde_json::from_reader(BufReader::new(file))?;
        if persisted.schema_version != SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported yield state schema version {}",
                    persisted.schema_version
                ),
            ));
        }
        for rule in &persisted.yields {
            rule.validate()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        }
        Ok(Self(persisted.yields))
    }

    pub fn save(&self, state_dir: &Path) -> io::Result<()> {
        let persisted = Persisted {
            schema_version: SCHEMA_VERSION,
            yields: &self.0,
        };
        let mut bytes = serde_json::to_vec(&persisted)?;
        bytes.push(b'\n');
        write_atomic(&state_dir.join(STATE_FILE), &bytes, true)
    }

    pub fn active(&self) -> &[Yield] {
        &self.0
    }

    pub fn start(&mut self, rule: Yield) {
        self.0.push(rule);
    }

    pub fn off(&mut self, project: Option<&str>) -> usize {
        let before = self.0.len();
        self.0
            .retain(|rule| project.is_some_and(|name| rule.project != name));
        before - self.0.len()
    }

    pub fn expire(&mut self, gate: &Gate, now: Timestamp) -> Vec<(String, &'static str)> {
        let mut ended = Vec::new();
        self.0.retain(|rule| {
            if let Some(reason) = rule.end_reason(gate, now) {
                ended.push((rule.project.clone(), reason));
                false
            } else {
                true
            }
        });
        ended
    }

    pub fn project_caps(&self) -> ProjectCaps<'_> {
        ProjectCaps::new(
            self.0
                .iter()
                .map(|rule| (rule.project.as_str(), rule.slots)),
        )
    }

    pub(super) fn done_projects(&self) -> BTreeSet<&str> {
        self.0
            .iter()
            .filter_map(|rule| {
                matches!(rule.until, Until::Done { .. }).then_some(rule.project.as_str())
            })
            .collect()
    }
}

/// Limits and scheduling priority derived from the active yields.
#[derive(Default)]
pub struct ProjectCaps<'a> {
    by_project: BTreeMap<&'a str, u32>,
    by_limit: BTreeSet<(u32, &'a str)>,
}

impl<'a> ProjectCaps<'a> {
    pub fn new(yields: impl IntoIterator<Item = (&'a str, u32)>) -> Self {
        let mut by_project = BTreeMap::<_, u32>::new();
        for (project, slots) in yields {
            let limit = by_project.entry(project).or_insert(slots);
            *limit = (*limit).min(slots);
        }
        let by_limit = by_project
            .iter()
            .map(|(&project, &slots)| (slots, project))
            .collect();
        Self {
            by_project,
            by_limit,
        }
    }

    pub(super) fn has_priority(&self, project: &str) -> bool {
        self.by_project.contains_key(project)
    }

    pub(super) fn limit_for(&self, project: &str) -> Option<(u32, &str)> {
        // There is one entry per yielding project, so only the first two can matter.
        self.by_limit
            .iter()
            .find(|(_, name)| *name != project)
            .copied()
    }

    pub(super) fn reason(&self, project: &str, total_weight: u64) -> Option<String> {
        let (limit, priority) = self.limit_for(project)?;
        (total_weight > u64::from(limit)).then(|| format!("yield_for_{priority}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::gate::{Env, JobLog, Request};

    fn time(seconds: i64) -> Timestamp {
        Timestamp::from_unix(1_900_000_000 + seconds, 0).unwrap()
    }

    fn rule(project: &str, slots: u32, until: Until) -> Yield {
        Yield::new(
            project.into(),
            slots,
            Some(until),
            time(0),
            ActorView {
                class: "human".into(),
                label: "cli".into(),
            },
        )
        .unwrap()
    }

    fn done() -> Yields {
        Yields(vec![rule(
            "priority",
            0,
            Until::Done {
                grace_seconds: DONE_GRACE_SECONDS,
            },
        )])
    }

    fn config() -> Config {
        Config::parse("[slot_rules.build]\nmin_slots = 1\nmax_slots = 1").unwrap()
    }

    fn submit(gate: &mut Gate, at: i64, grant: bool) -> String {
        let env = Env {
            slots: &BTreeMap::from([("build".into(), u32::from(grant))]),
            project_caps: &ProjectCaps::default(),
            frozen: false,
            hold_reason: &|_| None,
            lane_hold_reason: &|_| None,
        };
        let submitted = gate
            .submit(
                Request {
                    project: "priority".into(),
                    class: "build".into(),
                    weight: 1,
                    tags: Vec::new(),
                    lane: None,
                    label: String::new(),
                    log_path: None,
                    lease_seconds: Some(30),
                    retry: None,
                    mutex: None,
                },
                time(at),
                &env,
            )
            .unwrap();
        gate.tick(time(at), &env);
        submitted.id
    }

    #[test]
    fn timed_yields_end_independently_at_their_deadlines() {
        let gate = Gate::new(&config());
        let mut yields = Yields(vec![
            rule("alpha", 1, Until::At(time(100))),
            rule("beta", 2, Until::At(time(200))),
            rule("beta", 3, Until::At(time(300))),
        ]);

        assert!(yields.expire(&gate, time(99)).is_empty());
        assert_eq!(yields.project_caps().limit_for("batch"), Some((1, "alpha")));
        assert_eq!(yields.project_caps().limit_for("alpha"), Some((2, "beta")));
        assert_eq!(yields.project_caps().limit_for("beta"), Some((1, "alpha")));
        assert_eq!(
            yields.expire(&gate, time(100)),
            [("alpha".into(), "the deadline passed")]
        );
        assert_eq!(yields.project_caps().limit_for("batch"), Some((2, "beta")));
        assert_eq!(yields.project_caps().limit_for("beta"), None);
        assert_eq!(yields.expire(&gate, time(200)).len(), 1);
        assert_eq!(yields.project_caps().limit_for("batch"), Some((3, "beta")));
        assert_eq!(yields.expire(&gate, time(300)).len(), 1);
        assert_eq!(yields.project_caps().limit_for("batch"), None);
    }

    #[test]
    fn a_done_yield_reports_when_no_ticket_arrives() {
        let gate = Gate::new(&config());
        let mut yields = done();
        assert!(yields.expire(&gate, time(599)).is_empty());
        assert_eq!(
            yields.expire(&gate, time(600)),
            [("priority".into(), "no ticket arrived within 10 minutes")]
        );
    }

    #[test]
    fn queued_work_resets_the_done_grace_period() {
        let mut gate = Gate::new(&config());
        let mut yields = done();
        let live = submit(&mut gate, 20, true);
        gate.release(&live, None, time(30)).unwrap();
        gate.record_yield_finishes(&yields);
        assert!(yields.expire(&gate, time(89)).is_empty());

        let queued = submit(&mut gate, 89, false);
        assert!(yields.expire(&gate, time(900)).is_empty());
        gate.cancel(&queued, time(910)).unwrap();
        gate.record_yield_finishes(&yields);
        assert!(yields.expire(&gate, time(969)).is_empty());
        assert_eq!(
            yields.expire(&gate, time(970)),
            [("priority".into(), "the project finished its tickets")]
        );
    }

    #[test]
    fn restart_keeps_the_original_done_grace_even_after_history_is_flushed() {
        let dir = tempfile::tempdir().unwrap();
        let config = config();
        let mut gate = Gate::new(&config);
        let live = submit(&mut gate, -10, true);
        let yields = done();
        yields.save(dir.path()).unwrap();
        gate.release(&live, None, time(10)).unwrap();
        gate.record_yield_finishes(&yields);
        gate.save(dir.path()).unwrap();
        gate.flush_history(
            dir.path(),
            &JobLog::new(dir.path(), config.gate.job_log_bytes),
        )
        .unwrap();

        let gate = Gate::load(dir.path(), &config).unwrap();
        let mut restored = Yields::load(dir.path());
        assert_eq!(restored, yields);
        assert!(restored.expire(&gate, time(69)).is_empty());
        assert_eq!(
            restored.expire(&gate, time(70)),
            [("priority".into(), "the project finished its tickets")]
        );
    }

    #[test]
    fn restart_counts_grace_from_an_expired_lease_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let config = config();
        let mut gate = Gate::new(&config);
        let mut yields = done();
        submit(&mut gate, 10, true);
        gate.save(dir.path()).unwrap();
        let gate = Gate::load(dir.path(), &config).unwrap();

        assert!(yields.expire(&gate, time(99)).is_empty());
        assert_eq!(
            yields.expire(&gate, time(100)),
            [("priority".into(), "the project finished its tickets")]
        );
    }

    #[test]
    fn a_done_yield_ends_after_a_day_even_with_queued_work() {
        let mut gate = Gate::new(&config());
        let mut yields = done();
        submit(&mut gate, 10, false);

        assert!(yields.expire(&gate, time(86_399)).is_empty());
        assert_eq!(
            yields.expire(&gate, time(86_400)),
            [("priority".into(), "the 24-hour limit passed")]
        );
    }
}
