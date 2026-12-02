use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::{Config, ConfigError};
use crate::ledger::forecast::{DiskFloors, Forecast};
use crate::sample::{
    disk_metric, disk_mount, MetricValue, Reading, LOAD_METRICS, PRESSURE_METRICS, RAM_METRIC,
    SWAP_METRIC,
};
use crate::slots::{SlotChange, SlotSnapshot, Slots};
use crate::space::{alerts, Reports};
use crate::{Clock, Sample, Sampler};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    #[default]
    Ok,
    Warn,
    Freeze,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardLevel {
    #[default]
    Ok,
    Throttle,
    Freeze,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    state: GuardLevel,
    metrics: BTreeMap<String, MetricSnapshot>,
    #[serde(default, skip_serializing_if = "SlotSnapshot::is_empty")]
    slots: SlotSnapshot,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct MetricSnapshot {
    value: Option<MetricValue>,
    level: Level,
    misses: u8,
    unavailable: bool,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Status {
    schema_version: u64,
    pub state: GuardLevel,
    pub metrics: BTreeMap<String, MetricStatus>,
    pub slots: BTreeMap<String, u32>,
    #[serde(skip)]
    throttle_slots: BTreeMap<String, u32>,
    pub slot_reasons: Vec<SlotChange>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub paused_lanes: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub forecast: BTreeMap<String, Forecast>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub space: Reports,
}

impl Status {
    pub(crate) fn freeze_override_slots(&self) -> Option<&BTreeMap<String, u32>> {
        let mut machine_floor = false;
        for metric in self.metrics.values() {
            if metric.critical {
                return None;
            }
            machine_floor |= metric.level == Level::Freeze;
        }
        machine_floor.then_some(&self.throttle_slots)
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub struct MetricStatus {
    pub value: Option<MetricValue>,
    pub level: Level,
    pub availability: Availability,
    pub sampler_stale: bool,
    pub reason: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub critical: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Available,
    Unavailable,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Thresholds {
    warn_enter: MetricValue,
    warn_exit: MetricValue,
    freeze_enter: MetricValue,
    freeze_exit: MetricValue,
}

#[derive(Clone, Copy)]
pub(crate) enum MetricKind {
    Load,
    Pressure,
    BytesAbove,
    BytesBelow,
    BtrfsUnallocatedBytes,
    BtrfsMetadataUsedPercent,
}

impl MetricKind {
    fn below_floor(self) -> bool {
        matches!(self, Self::BytesBelow | Self::BtrfsUnallocatedBytes)
    }

    pub(crate) fn normalize(self, value: MetricValue) -> Option<MetricValue> {
        match (self, value) {
            (
                Self::BytesAbove | Self::BytesBelow | Self::BtrfsUnallocatedBytes,
                MetricValue::Bytes(_),
            ) => Some(value),
            (
                Self::BytesAbove | Self::BytesBelow | Self::BtrfsUnallocatedBytes,
                MetricValue::Scalar(_),
            ) => None,
            (Self::Load | Self::Pressure | Self::BtrfsMetadataUsedPercent, value) => {
                let scalar = match value {
                    MetricValue::Scalar(scalar) => scalar,
                    MetricValue::Bytes(integer) => integer as f64,
                };
                (scalar.is_finite()
                    && scalar >= 0.0
                    && (matches!(self, Self::Load) || scalar <= 100.0))
                    .then_some(MetricValue::Scalar(scalar))
            }
        }
    }

    // Greater means greater resource pressure, regardless of the metric's units.
    fn compare(self, value: MetricValue, threshold: MetricValue) -> Option<Ordering> {
        let order = match (value, threshold) {
            (MetricValue::Bytes(value), MetricValue::Bytes(threshold)) => value.cmp(&threshold),
            (MetricValue::Scalar(value), MetricValue::Scalar(threshold)) => {
                value.partial_cmp(&threshold)?
            }
            _ => return None,
        };
        Some(if self.below_floor() {
            order.reverse()
        } else {
            order
        })
    }

    pub(crate) fn enters(self, value: MetricValue, threshold: MetricValue) -> bool {
        self.compare(value, threshold) == Some(Ordering::Greater)
    }

    pub(crate) fn exits(self, value: MetricValue, threshold: MetricValue) -> bool {
        matches!(
            self.compare(value, threshold),
            Some(Ordering::Less | Ordering::Equal)
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Rule {
    kind: MetricKind,
    thresholds: Thresholds,
}

impl Rule {
    fn disk_floors(self) -> Option<DiskFloors> {
        let MetricValue::Bytes(soft_bytes) = self.thresholds.warn_enter else {
            return None;
        };
        let MetricValue::Bytes(hard_bytes) = self.thresholds.freeze_enter else {
            return None;
        };
        Some(DiskFloors {
            soft_bytes,
            hard_bytes,
        })
    }

    fn from_limit(kind: MetricKind, limit: MetricValue) -> Self {
        let [warn_exit, warn_enter, freeze_exit] = if kind.below_floor() {
            [120, 110, 105]
        } else {
            [80, 90, 95]
        }
        .map(|percent| match limit {
            MetricValue::Bytes(bytes) => {
                let scaled = u128::from(bytes) * u128::from(percent as u64) / 100;
                MetricValue::Bytes(u64::try_from(scaled).unwrap_or(u64::MAX))
            }
            MetricValue::Scalar(value) => MetricValue::Scalar(value * (f64::from(percent) / 100.0)),
        });
        Self {
            kind,
            thresholds: Thresholds {
                warn_enter,
                warn_exit,
                freeze_enter: limit,
                freeze_exit,
            },
        }
    }

    fn from_thresholds(kind: MetricKind, thresholds: Thresholds) -> Option<Self> {
        let thresholds = Thresholds {
            warn_enter: kind.normalize(thresholds.warn_enter)?,
            warn_exit: kind.normalize(thresholds.warn_exit)?,
            freeze_enter: kind.normalize(thresholds.freeze_enter)?,
            freeze_exit: kind.normalize(thresholds.freeze_exit)?,
        };
        let ordered = kind.compare(thresholds.warn_exit, thresholds.warn_enter)? == Ordering::Less
            && kind.compare(thresholds.warn_enter, thresholds.freeze_exit)? != Ordering::Greater
            && kind.compare(thresholds.freeze_exit, thresholds.freeze_enter)? == Ordering::Less;
        ordered.then_some(Self { kind, thresholds })
    }

    fn next_level(self, level: Level, value: MetricValue) -> Level {
        let thresholds = self.thresholds;
        match level {
            Level::Ok if self.kind.enters(value, thresholds.warn_enter) => Level::Warn,
            Level::Warn if self.kind.enters(value, thresholds.freeze_enter) => Level::Freeze,
            Level::Warn if self.kind.exits(value, thresholds.warn_exit) => Level::Ok,
            Level::Freeze if self.kind.exits(value, thresholds.freeze_exit) => Level::Warn,
            _ => level,
        }
    }

    fn threshold_description(self, metric: &MetricSnapshot) -> String {
        let thresholds = self.thresholds;
        let (label, value, exit) = match metric.level {
            Level::Ok => ("warn enter", thresholds.warn_enter, false),
            Level::Warn => match metric.value {
                Some(value) if self.kind.enters(value, thresholds.freeze_enter) => {
                    ("freeze enter", thresholds.freeze_enter, false)
                }
                _ => ("warn exit", thresholds.warn_exit, true),
            },
            Level::Freeze => match metric.value {
                Some(value) if self.kind.enters(value, thresholds.freeze_enter) => {
                    ("freeze enter", thresholds.freeze_enter, false)
                }
                _ => ("freeze exit", thresholds.freeze_exit, true),
            },
        };
        let comparison = match (self.kind.below_floor(), exit) {
            (false, false) => ">",
            (false, true) => "<=",
            (true, false) => "<",
            (true, true) => ">=",
        };
        format!("{label} {comparison} {value}")
    }
}

pub(crate) fn metric_kinds(config: &Config) -> BTreeMap<String, MetricKind> {
    let mut kinds = BTreeMap::new();
    kinds.extend(LOAD_METRICS.map(|name| (name.to_owned(), MetricKind::Load)));
    for (_, names) in PRESSURE_METRICS {
        kinds.extend(names.map(|name| (name.to_owned(), MetricKind::Pressure)));
    }
    kinds.insert(RAM_METRIC.to_owned(), MetricKind::BytesBelow);
    kinds.insert(SWAP_METRIC.to_owned(), MetricKind::BytesAbove);
    kinds.extend(
        config
            .mounts
            .keys()
            .map(|name| (disk_metric(name), MetricKind::BytesBelow)),
    );
    for name in config.space.keys() {
        let [unallocated, metadata] = alerts::names(name);
        kinds.insert(unallocated, MetricKind::BtrfsUnallocatedBytes);
        kinds.insert(metadata, MetricKind::BtrfsMetadataUsedPercent);
    }
    kinds
}

pub(crate) fn metric_rules(config: &Config) -> Result<BTreeMap<String, Option<Rule>>, ConfigError> {
    let kinds = metric_kinds(config);
    let floors = &config.floors;
    let mut limits = BTreeMap::new();
    for (name, limit) in [
        (LOAD_METRICS[0], floors.load_1m_max.map(MetricValue::Scalar)),
        (
            RAM_METRIC,
            floors.ram_available_min_bytes.map(MetricValue::Bytes),
        ),
        (
            SWAP_METRIC,
            floors.swap_used_max_bytes.map(MetricValue::Bytes),
        ),
    ] {
        if let Some(limit) = limit {
            limits.insert(name.to_owned(), limit);
        }
    }
    limits.extend(
        floors
            .disk_free_min_bytes
            .iter()
            .map(|(name, bytes)| (disk_metric(name), MetricValue::Bytes(*bytes))),
    );

    for (name, settings) in &config.space {
        let [unallocated, metadata] = alerts::names(name);
        limits.insert(
            unallocated,
            MetricValue::Bytes(settings.unallocated_min_bytes),
        );
        limits.insert(
            metadata,
            MetricValue::Scalar(settings.metadata_used_max_percent),
        );
    }

    let invalid = |name: &str, detail: &str| {
        ConfigError::new(
            "E_GUARD_CONFIG_THRESHOLDS",
            format!("floors.thresholds.{name}: {detail}"),
        )
    };
    for name in floors.thresholds.keys() {
        if !kinds.contains_key(name) {
            return Err(invalid(name, "unknown metric"));
        }
        if limits.contains_key(name) {
            return Err(invalid(name, "metric already has a floor"));
        }
    }

    kinds.into_iter().map(|(name, kind)| {
        let rule = match floors.thresholds.get(&name) {
            Some(thresholds) => Some(Rule::from_thresholds(kind, *thresholds).ok_or_else(|| {
                invalid(&name, "thresholds need valid units and must be ordered from warn exit to warn enter to freeze exit to freeze enter in order of increasing pressure")
            })?),
            None => limits.get(&name).map(|limit| Rule::from_limit(kind, *limit)),
        };
        Ok((name, rule))
    }).collect()
}

struct Metric {
    snapshot: MetricSnapshot,
    rule: Option<Rule>,
    changed_at: Option<Instant>,
}

impl Metric {
    fn update(&mut self, reading: Option<&Reading>, now: Instant, dwell: Duration) {
        match reading {
            Some(Reading::Value(value)) => {
                self.snapshot.value = Some(*value);
                self.snapshot.unavailable = false;
                self.snapshot.misses = 0;
                if let Some(rule) = self.rule {
                    let level = rule.next_level(self.snapshot.level, *value);
                    if level != self.snapshot.level
                        && self
                            .changed_at
                            .is_none_or(|changed| now.duration_since(changed) >= dwell)
                    {
                        self.snapshot.level = level;
                        self.changed_at = Some(now);
                    }
                }
            }
            Some(Reading::Unavailable) => {
                self.snapshot.value = None;
                self.snapshot.unavailable = true;
                self.snapshot.misses = 0;
            }
            None => {
                self.snapshot.misses = self.snapshot.misses.saturating_add(1).min(3);
            }
        }
    }

    fn status(&self, name: &str) -> MetricStatus {
        let snapshot = &self.snapshot;
        let sampler_stale = snapshot.misses >= 3;
        let threshold = self.rule.map_or_else(
            || "no floor configured".to_owned(),
            |rule| rule.threshold_description(snapshot),
        );
        let (availability, reason) = match (sampler_stale, snapshot.unavailable, snapshot.value) {
            (true, _, value) => {
                let value = value.map_or_else(String::new, |value| format!(", last value {value}"));
                (
                    Availability::Unknown,
                    format!("{name}: unknown (sampler stale{value}, {threshold})"),
                )
            }
            (false, true, _) => (
                Availability::Unavailable,
                format!("{name}: unavailable ({threshold})"),
            ),
            (false, false, Some(value)) => {
                let level = match snapshot.level {
                    Level::Ok => "ok",
                    Level::Warn => "warn",
                    Level::Freeze => "freeze",
                };
                (
                    Availability::Available,
                    format!("{name}: {value} ({level}, {threshold})"),
                )
            }
            (false, false, None) => (
                Availability::Unknown,
                format!("{name}: unknown ({threshold})"),
            ),
        };
        MetricStatus {
            value: snapshot.value,
            level: snapshot.level,
            availability,
            sampler_stale,
            reason,
            critical: snapshot.level == Level::Freeze && disk_mount(name).is_some(),
        }
    }
}

pub struct Evaluator {
    state: GuardLevel,
    metrics: BTreeMap<String, Metric>,
    changed_at: Option<Instant>,
    dwell: Duration,
    release_spacing: Duration,
    slots: Slots,
    lane_mounts: BTreeMap<String, String>,
}

impl Evaluator {
    pub fn new(
        config: &Config,
        mut snapshot: Snapshot,
        clock: &impl Clock,
    ) -> Result<Self, ConfigError> {
        let now = clock.now();
        let restored = !snapshot.metrics.is_empty();
        let metrics = metric_rules(config)?
            .into_iter()
            .map(|(name, rule)| {
                let saved = snapshot.metrics.remove(&name);
                let changed_at = saved.as_ref().map(|_| now);
                let mut snapshot = saved.unwrap_or_default();
                if rule.is_none() {
                    snapshot.level = Level::Ok;
                }
                (
                    name,
                    Metric {
                        snapshot,
                        rule,
                        changed_at,
                    },
                )
            })
            .collect();
        Ok(Self {
            state: snapshot.state,
            metrics,
            changed_at: restored.then_some(now),
            dwell: Duration::from_secs(u64::from(config.minimum_dwell_seconds)),
            release_spacing: Duration::from_secs(u64::from(config.release_spacing_seconds)),
            slots: Slots::new(config, snapshot.slots, snapshot.state, now)?,
            lane_mounts: config
                .ledger
                .lanes
                .iter()
                .filter_map(|(lane, settings)| Some((lane.clone(), settings.mount.clone()?)))
                .collect(),
        })
    }

    /// Update the evaluator and report the mounts that entered their hard floor.
    pub fn refresh(&mut self, clock: &impl Clock, sampler: &impl Sampler) -> Vec<String> {
        self.refresh_readings(clock, sampler.sample().ok().as_ref())
    }

    /// Update the evaluator using readings already collected for publication.
    pub fn refresh_readings(&mut self, clock: &impl Clock, sample: Option<&Sample>) -> Vec<String> {
        let now = clock.now();
        let mut hard_crossings = Vec::new();
        for (name, metric) in &mut self.metrics {
            let previous_level = metric.snapshot.level;
            metric.update(sample.and_then(|data| data.get(name)), now, self.dwell);
            if previous_level != Level::Freeze && metric.snapshot.level == Level::Freeze {
                if let Some(mount) = disk_mount(name) {
                    hard_crossings.push(mount.to_owned());
                }
            }
        }
        let desired = self
            .metrics
            .values()
            .map(|metric| match metric.snapshot.level {
                Level::Ok => GuardLevel::Ok,
                Level::Warn => GuardLevel::Throttle,
                Level::Freeze => GuardLevel::Freeze,
            })
            .max()
            .unwrap_or_default();
        let floors_sampled = sample.is_some()
            && self
                .metrics
                .values()
                .all(|metric| metric.rule.is_none() || metric.snapshot.misses == 0);
        let next = match desired.cmp(&self.state) {
            Ordering::Greater => desired,
            Ordering::Less
                if floors_sampled
                    && self.changed_at.is_none_or(|changed| {
                        now.duration_since(changed) >= self.release_spacing
                    }) =>
            {
                match self.state {
                    GuardLevel::Freeze => GuardLevel::Throttle,
                    GuardLevel::Throttle | GuardLevel::Ok => GuardLevel::Ok,
                }
            }
            _ => self.state,
        };
        if next != self.state {
            self.state = next;
            self.changed_at = Some(now);
        }
        self.slots.refresh(self.state, sample, floors_sampled, now);
        hard_crossings
    }

    pub fn fresh_disk_readings(&self) -> impl Iterator<Item = (&str, u64)> {
        self.metrics.iter().filter_map(|(name, metric)| {
            let mount = disk_mount(name)?;
            let MetricValue::Bytes(free_bytes) = metric.snapshot.value? else {
                return None;
            };
            (metric.snapshot.misses == 0).then_some((mount, free_bytes))
        })
    }

    pub fn disk_floors(&self, mount: &str) -> Option<DiskFloors> {
        self.metrics.get(&disk_metric(mount))?.rule?.disk_floors()
    }

    pub fn lanes_on_mount<'a>(&'a self, mount: &'a str) -> impl Iterator<Item = &'a str> {
        self.lane_mounts
            .iter()
            .filter_map(move |(lane, mapped)| (mapped == mount).then_some(lane.as_str()))
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            state: self.state,
            metrics: self
                .metrics
                .iter()
                .map(|(name, metric)| (name.clone(), metric.snapshot.clone()))
                .collect(),
            slots: self.slots.snapshot(),
        }
    }

    pub fn status(&self) -> Status {
        Status {
            schema_version: 2,
            state: self.state,
            metrics: self
                .metrics
                .iter()
                .map(|(name, metric)| (name.clone(), metric.status(name)))
                .collect(),
            slots: self.slots.counts(),
            throttle_slots: self.slots.throttle_counts(),
            slot_reasons: self.slots.history(),
            forecast: BTreeMap::new(),
            space: Reports::new(),
            paused_lanes: self
                .lane_mounts
                .iter()
                .filter_map(|(lane, mount)| {
                    let level = match self.metrics.get(&disk_metric(mount))?.snapshot.level {
                        Level::Warn => "soft",
                        Level::Freeze => "hard",
                        Level::Ok => return None,
                    };
                    Some((lane.clone(), format!("disk_{level}_floor_{mount}")))
                })
                .collect(),
        }
    }
}

#[cfg(test)]
#[path = "floors_tests.rs"]
mod tests;
