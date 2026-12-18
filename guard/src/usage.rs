use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_core::fsutil::write_atomic;
use oxidepm_time::Timestamp;
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

use crate::config::UsageConfig;
use crate::holds::HoldRule;

const FILE_NAME: &str = "usage.json";
const MAX_STATE_BYTES: u64 = 1024 * 1024;
const EVENT_LIMIT: usize = 64;

/// A percentage with one decimal place, stored in tenths for exact comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Percent(u16);

impl Percent {
    pub(crate) const fn whole(value: u16) -> Self {
        Self(value * 10)
    }

    fn below(self, level: Self, margin: Self) -> bool {
        i32::from(self.0) < i32::from(level.0) - i32::from(margin.0)
    }
}

impl std::str::FromStr for Percent {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const ERROR: &str = "percent must be in 0..=100 with at most one decimal place";
        let (whole, decimal) = match text.split_once('.') {
            Some((whole, decimal))
                if decimal.len() == 1 && decimal.as_bytes()[0].is_ascii_digit() =>
            {
                (whole, u16::from(decimal.as_bytes()[0] - b'0'))
            }
            Some(_) => return Err(ERROR),
            None => (text, 0),
        };
        if whole.is_empty() || !whole.bytes().all(|digit| digit.is_ascii_digit()) {
            return Err(ERROR);
        }
        let whole: u16 = whole.parse().map_err(|_| ERROR)?;
        if whole > 100 || (whole == 100 && decimal != 0) {
            return Err(ERROR);
        }
        Ok(Self(whole * 10 + decimal))
    }
}

impl fmt::Display for Percent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (f64::from(self.0) / 10.0).fmt(f)
    }
}

impl Serialize for Percent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(f64::from(self.0) / 10.0)
    }
}

impl<'de> Deserialize<'de> for Percent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let percent = f64::deserialize(deserializer)?;
        let tenths = (percent * 10.0).round();
        if !(0.0..=100.0).contains(&percent) || percent != tenths / 10.0 {
            return Err(de::Error::custom(
                "percent must be in 0..=100 with at most one decimal place",
            ));
        }
        Ok(Self(tenths as u16))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    Notify,
    StopWriters,
    Critical,
    MeterStale,
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ok => "ok",
            Self::Notify => "notify",
            Self::StopWriters => "stop_writers",
            Self::Critical => "critical",
            Self::MeterStale => "meter_stale",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Threshold {
    pub level: Level,
    pub percent: Percent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageEvent {
    pub label: String,
    pub level: Level,
    pub percent: Percent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<Percent>,
    pub at: Timestamp,
}

impl UsageEvent {
    pub fn audit_note(&self) -> Option<String> {
        matches!(self.level, Level::Notify | Level::Critical).then(|| {
            format!(
                "usage {}: {} at {}% (threshold {}%)",
                self.label,
                self.level,
                self.percent,
                self.threshold.expect("threshold event")
            )
        })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageStatus {
    pub meters: BTreeMap<String, MeterStatus>,
    pub events: Vec<UsageEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeterStatus {
    pub percent: Option<Percent>,
    pub age_seconds: Option<i64>,
    pub received_at: Option<Timestamp>,
    pub level: Level,
    pub stale: bool,
    pub fired_levels: BTreeSet<Threshold>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTracker {
    meters: BTreeMap<String, Meter>,
    events: Vec<UsageEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Meter {
    percent: Percent,
    received_at: Timestamp,
    fired: BTreeSet<Threshold>,
    reset_window: Option<i64>,
    stale_reported: bool,
    writers: Option<WriterLease>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WriterLease {
    tag: String,
    threshold: Percent,
    expires_at: Timestamp,
}

impl UsageTracker {
    pub fn read(dir: &Path) -> io::Result<Self> {
        let path = dir.join(FILE_NAME);
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "usage state must be a regular file with owner-only permissions",
                ));
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "usage state must be a regular file with owner-only permissions",
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "usage state file is too large",
            ));
        }
        let tracker: Self = serde_json::from_slice(&bytes)?;
        if tracker.events.len() > EVENT_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "usage state has too many events",
            ));
        }
        Ok(tracker)
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(self)?;
        bytes.push(b'\n');
        write_atomic(&dir.join(FILE_NAME), &bytes, true)
    }

    /// Advance time and optionally take a batch of readings at the same receive time.
    pub fn advance(
        &mut self,
        settings: &BTreeMap<String, UsageConfig>,
        readings: &BTreeMap<String, Percent>,
        now: Timestamp,
    ) -> Result<Vec<UsageEvent>, String> {
        for label in readings.keys() {
            if !settings.contains_key(label) {
                return Err(format!("unknown usage meter {label:?}"));
            }
        }
        self.meters.retain(|label, _| settings.contains_key(label));
        let mut events = Vec::new();
        for (label, config) in settings {
            let window = config
                .reset_hour_utc
                .map(|hour| (now.unix_seconds() - i64::from(hour) * 3600).div_euclid(86_400));
            if let Some(meter) = self.meters.get_mut(label) {
                meter.tick(label, config, now, window, &mut events);
            }
            if let Some(&percent) = readings.get(label) {
                let meter = self.meters.entry(label.clone()).or_insert_with(|| Meter {
                    percent,
                    received_at: now,
                    fired: BTreeSet::new(),
                    reset_window: window,
                    stale_reported: false,
                    writers: None,
                });
                meter.record(label, config, percent, now, &mut events);
            }
        }
        self.events.extend(events.iter().cloned());
        let excess = self.events.len().saturating_sub(EVENT_LIMIT);
        self.events.drain(..excess);
        Ok(events)
    }

    pub fn status(&self, settings: &BTreeMap<String, UsageConfig>, now: Timestamp) -> UsageStatus {
        UsageStatus {
            meters: settings
                .iter()
                .map(|(label, config)| {
                    let meter = self.meters.get(label);
                    let stale = meter.is_none_or(|meter| meter.is_stale(config, now));
                    let fired_levels =
                        meter.map_or_else(BTreeSet::new, |meter| meter.fired.clone());
                    let level = if stale {
                        Level::MeterStale
                    } else {
                        let writers = meter.and_then(|meter| meter.lease(config, now)).is_some();
                        fired_levels
                            .iter()
                            .map(|threshold| threshold.level)
                            .filter(|level| *level != Level::StopWriters)
                            .chain(writers.then_some(Level::StopWriters))
                            .max()
                            .unwrap_or(Level::Ok)
                    };
                    (
                        label.clone(),
                        MeterStatus {
                            percent: meter.map(|meter| meter.percent),
                            received_at: meter.map(|meter| meter.received_at),
                            age_seconds: meter
                                .map(|meter| (now - meter.received_at).as_secs().max(0)),
                            level,
                            stale,
                            fired_levels,
                        },
                    )
                })
                .collect(),
            events: self.events.clone(),
        }
    }

    pub fn hold_rules(
        &self,
        settings: &BTreeMap<String, UsageConfig>,
        now: Timestamp,
    ) -> Vec<HoldRule> {
        self.meters
            .iter()
            .filter_map(|(label, meter)| {
                let lease = meter.lease(settings.get(label)?, now)?;
                Some(HoldRule {
                    tag: lease.tag.clone(),
                    reason: format!("Usage threshold reached for {label}"),
                    owner: ActorView {
                        class: "system".into(),
                        label: format!("usage:{label}"),
                    },
                    expires_at: lease.expires_at,
                })
            })
            .collect()
    }
}

impl Meter {
    fn is_stale(&self, config: &UsageConfig, now: Timestamp) -> bool {
        self.stale_reported || now - self.received_at >= config.stale_after()
    }

    fn lease(&self, config: &UsageConfig, now: Timestamp) -> Option<&WriterLease> {
        self.writers.as_ref().filter(|lease| {
            !self.is_stale(config, now)
                && lease.expires_at > now
                && config.stop_writers() == Some((lease.threshold, lease.tag.as_str()))
                && !self.percent.below(lease.threshold, config.margin_points)
        })
    }

    fn tick(
        &mut self,
        label: &str,
        config: &UsageConfig,
        now: Timestamp,
        window: Option<i64>,
        events: &mut Vec<UsageEvent>,
    ) {
        if self.is_stale(config, now) && !self.stale_reported {
            self.stale_reported = true;
            events.push(UsageEvent {
                label: label.into(),
                level: Level::MeterStale,
                percent: self.percent,
                threshold: None,
                at: now,
            });
        }
        match (self.reset_window, window) {
            (Some(last), Some(current)) if current > last => {
                self.fired.clear();
                self.reset_window = window;
            }
            (_, None) | (None, _) => self.reset_window = window,
            _ => {}
        }
        self.fired
            .retain(|threshold| config.has_threshold(*threshold));
        if self.lease(config, now).is_none() {
            self.writers = None;
        }
    }

    fn record(
        &mut self,
        label: &str,
        config: &UsageConfig,
        percent: Percent,
        now: Timestamp,
        events: &mut Vec<UsageEvent>,
    ) {
        self.percent = percent;
        self.received_at = now;
        self.stale_reported = false;
        self.fired
            .retain(|threshold| !percent.below(threshold.percent, config.margin_points));
        for threshold in config.thresholds() {
            if percent >= threshold.percent && self.fired.insert(threshold) {
                events.push(UsageEvent {
                    label: label.into(),
                    level: threshold.level,
                    percent,
                    threshold: Some(threshold.percent),
                    at: now,
                });
            }
        }
        if let Some((threshold, tag)) = config.stop_writers() {
            if percent >= threshold {
                self.writers =
                    now.checked_add(config.stale_after() * 2)
                        .map(|expires_at| WriterLease {
                            tag: tag.into(),
                            threshold,
                            expires_at,
                        });
            } else if percent.below(threshold, config.margin_points) {
                self.writers = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use oxidepm_time::{Date, SignedDuration};

    use super::*;
    use crate::config::Config;

    fn at(hour: u32, minute: u32) -> Timestamp {
        Date::from_ymd(2030, 1, 1)
            .unwrap()
            .at_midnight_utc()
            .unwrap()
            + SignedDuration::from_hours(i64::from(hour))
            + SignedDuration::from_mins(i64::from(minute))
    }

    fn config(extra: &str) -> BTreeMap<String, UsageConfig> {
        Config::parse(&format!(
            "[usage.build]\nnotify_levels = [50, 75, 90]\nstop_writers_level = 95\n\
             stop_writers_tag = 'agent:build'\n{extra}"
        ))
        .unwrap()
        .usage
    }

    fn record(
        tracker: &mut UsageTracker,
        config: &BTreeMap<String, UsageConfig>,
        value: &str,
        at: Timestamp,
    ) -> Vec<(Level, Option<Percent>)> {
        tracker
            .advance(
                config,
                &BTreeMap::from([("build".into(), value.parse().unwrap())]),
                at,
            )
            .unwrap()
            .into_iter()
            .map(|event| (event.level, event.threshold))
            .collect()
    }

    fn tick(
        tracker: &mut UsageTracker,
        config: &BTreeMap<String, UsageConfig>,
        at: Timestamp,
    ) -> Vec<UsageEvent> {
        tracker.advance(config, &BTreeMap::new(), at).unwrap()
    }

    #[test]
    fn levels_fire_once_and_rearm_strictly_below_the_margin() {
        let settings = config("");
        let mut tracker = UsageTracker::default();
        let start = at(1, 0);
        assert!(record(&mut tracker, &settings, "49.9", start).is_empty());
        let events = record(&mut tracker, &settings, "97", start);
        assert_eq!(
            events,
            [
                (Level::Notify, Some(Percent::whole(50))),
                (Level::Notify, Some(Percent::whole(75))),
                (Level::Notify, Some(Percent::whole(90))),
                (Level::StopWriters, Some(Percent::whole(95))),
                (Level::Critical, Some(Percent::whole(97))),
            ]
        );
        assert!(record(&mut tracker, &settings, "100", start).is_empty());
        assert!(record(&mut tracker, &settings, "47.0", start).is_empty());
        assert_eq!(record(&mut tracker, &settings, "97", start), events[1..]);
        assert!(record(&mut tracker, &settings, "46.9", start).is_empty());
        assert_eq!(record(&mut tracker, &settings, "97", start), events);
    }

    #[test]
    fn a_fresh_high_reading_renews_the_hold_and_the_margin_controls_lift() {
        let settings = config("");
        let mut tracker = UsageTracker::default();
        let now = at(1, 0);
        record(&mut tracker, &settings, "94.9", now);
        assert!(tracker.hold_rules(&settings, now).is_empty());

        record(&mut tracker, &settings, "95", now);
        let [rule]: [HoldRule; 1] = tracker.hold_rules(&settings, now).try_into().unwrap();
        rule.validate(now).unwrap();
        assert_eq!(rule.owner.class, "system");
        assert_eq!(rule.owner.label, "usage:build");
        assert_eq!(rule.expires_at, at(2, 0));

        assert!(tick(&mut tracker, &settings, at(1, 5)).is_empty());
        assert_eq!(tracker.hold_rules(&settings, at(1, 5)), [rule]);
        assert!(record(&mut tracker, &settings, "96", at(1, 10)).is_empty());
        let renewed = tracker.hold_rules(&settings, at(1, 10));
        assert_eq!(renewed[0].expires_at, at(2, 10));
        record(&mut tracker, &settings, "92", at(1, 15));
        assert_eq!(tracker.hold_rules(&settings, at(1, 15)), renewed);
        record(&mut tracker, &settings, "91.9", at(1, 20));
        assert!(tracker.hold_rules(&settings, at(1, 20)).is_empty());
        assert_eq!(
            record(&mut tracker, &settings, "95", at(1, 25)),
            [(Level::StopWriters, Some(Percent::whole(95)))]
        );
    }

    #[test]
    fn a_stale_meter_releases_its_lease_without_rearming_thresholds() {
        let settings = config("stale_after_minutes = 5");
        let mut tracker = UsageTracker::default();
        record(&mut tracker, &settings, "99", at(1, 0));
        assert!(tick(&mut tracker, &settings, at(1, 4)).is_empty());
        assert_eq!(tracker.hold_rules(&settings, at(1, 4)).len(), 1);

        let [event]: [UsageEvent; 1] = tick(&mut tracker, &settings, at(1, 5)).try_into().unwrap();
        assert_eq!(event.level, Level::MeterStale);
        assert!(tracker.hold_rules(&settings, at(1, 5)).is_empty());
        let status = tracker.status(&settings, at(1, 5));
        assert_eq!(status.meters["build"].age_seconds, Some(300));
        assert!(status.meters["build"].stale);
        assert_eq!(status.meters["build"].level, Level::MeterStale);
        assert!(tick(&mut tracker, &settings, at(1, 6)).is_empty());

        assert!(record(&mut tracker, &settings, "94", at(1, 7)).is_empty());
        assert!(tracker.hold_rules(&settings, at(1, 7)).is_empty());
        assert!(record(&mut tracker, &settings, "99", at(1, 8)).is_empty());
        assert_eq!(tracker.hold_rules(&settings, at(1, 8)).len(), 1);
    }

    #[test]
    fn the_daily_reset_waits_for_a_new_reading_and_keeps_an_active_hold() {
        let settings = config("reset_hour_utc = 2");
        let mut tracker = UsageTracker::default();
        let before = at(1, 59);
        let first = record(&mut tracker, &settings, "98", before);
        assert_eq!(first.len(), 5);
        assert!(tick(&mut tracker, &settings, at(2, 0)).is_empty());
        assert_eq!(tracker.hold_rules(&settings, at(2, 0)).len(), 1);
        assert_eq!(record(&mut tracker, &settings, "98", at(2, 1)), first);
        assert!(record(&mut tracker, &settings, "98", at(2, 2)).is_empty());
        assert!(record(&mut tracker, &settings, "98", before).is_empty());
        assert!(record(&mut tracker, &settings, "98", at(2, 3)).is_empty());
    }

    #[test]
    fn restart_preserves_reading_events_and_fired_levels() {
        let dir = tempfile::tempdir().unwrap();
        let settings = config("");
        let mut tracker = UsageTracker::default();
        record(&mut tracker, &settings, "98.5", at(1, 0));
        tracker.save(dir.path()).unwrap();
        assert_eq!(
            fs::metadata(dir.path().join(FILE_NAME))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let mut restarted = UsageTracker::read(dir.path()).unwrap();
        assert_eq!(restarted, tracker);
        assert_eq!(
            restarted.status(&settings, at(1, 1)).meters["build"].age_seconds,
            Some(60)
        );
        assert!(record(&mut restarted, &settings, "98.5", at(1, 1)).is_empty());
        assert_eq!(restarted.status(&settings, at(1, 1)).events.len(), 5);
    }

    #[test]
    fn event_history_keeps_the_latest_sixty_four_events() {
        let settings = config("");
        let mut tracker = UsageTracker::default();
        let start = at(1, 0);
        for round in 0..20 {
            let now = start + SignedDuration::from_secs(round);
            record(&mut tracker, &settings, "98", now);
            record(&mut tracker, &settings, "0", now);
        }
        let status = tracker.status(&settings, start + SignedDuration::from_secs(19));
        assert_eq!(status.events.len(), 64);
        assert_eq!(
            status.events.first().unwrap().at,
            start + SignedDuration::from_secs(7)
        );
        assert_eq!(
            status.events.last().unwrap().at,
            start + SignedDuration::from_secs(19)
        );
    }

    #[test]
    fn refuses_symlink_and_oversized_usage_files() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        write_atomic(&target, b"{\"meters\":{},\"events\":[]}\n", true).unwrap();
        let path = dir.path().join(FILE_NAME);
        symlink(&target, &path).unwrap();
        let err = UsageTracker::read(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        fs::remove_file(&path).unwrap();
        let huge = vec![b' '; 1024 * 1024 + 64];
        write_atomic(&path, &huge, true).unwrap();
        let err = UsageTracker::read(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("too large"), "{err}");
    }
}
