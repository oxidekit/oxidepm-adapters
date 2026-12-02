use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use oxidepm_core::validate::check_tag;
use serde::{Deserialize, Serialize};

use crate::config::{Config, ConfigError, MetricSlotRule, SlotRule};
use crate::floors::{metric_kinds, GuardLevel, MetricKind};
use crate::sample::{MetricValue, Reading, Sample};

const HISTORY_LIMIT: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct SlotSnapshot {
    pools: BTreeMap<String, PoolSnapshot>,
    history: VecDeque<SlotChange>,
}

impl SlotSnapshot {
    pub(crate) fn is_empty(&self) -> bool {
        self.pools.is_empty() && self.history.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct PoolSnapshot {
    slots: u32,
    active: BTreeSet<String>,
    last_limit: LimitSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LimitSource {
    State(GuardLevel),
    Metric { rule: String, metric: String },
}

impl LimitSource {
    fn reason(&self, state: GuardLevel, sample: Option<&Sample>) -> String {
        match self {
            Self::State(level) => {
                let rule = match level {
                    GuardLevel::Ok => "max_slots",
                    GuardLevel::Throttle => "throttle_slots",
                    GuardLevel::Freeze => "freeze_slots",
                };
                let value = match state {
                    GuardLevel::Ok => "ok",
                    GuardLevel::Throttle => "throttle",
                    GuardLevel::Freeze => "freeze",
                };
                format!("guard_state={value} (rule {rule})")
            }
            Self::Metric { rule, metric } => {
                let value = reading(sample, metric)
                    .map_or_else(|| "unknown".to_owned(), |value| value.to_string());
                format!("{metric}={value} (rule {rule})")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotChange {
    pub pool: String,
    pub from: u32,
    pub to: u32,
    pub reason: String,
}

pub(crate) struct Slots {
    pools: BTreeMap<String, Pool>,
    history: VecDeque<SlotChange>,
}

impl Slots {
    pub(crate) fn new(
        config: &Config,
        mut saved: SlotSnapshot,
        state: GuardLevel,
        now: Instant,
    ) -> Result<Self, ConfigError> {
        let mut pools = compile_pools(config)?;
        trim_history(&mut saved.history, HISTORY_LIMIT);
        for (name, pool) in &mut pools {
            if let Some(snapshot) = saved.pools.remove(name) {
                pool.current = snapshot;
                pool.current
                    .active
                    .retain(|rule| pool.metrics.contains_key(rule));
                pool.changed_at = Some(now);
                let before = pool.current.slots;
                let slots = before.clamp(pool.min, pool.max);
                if slots != before {
                    let rule = if slots > before {
                        "min_slots"
                    } else {
                        "max_slots"
                    };
                    let reason = format!("slot_bounds={}..={} (rule {rule})", pool.min, pool.max);
                    record(&mut saved.history, pool.set(name, slots, reason, now));
                }
                if let Some(change) = pool.refresh(name, state, None, false, now) {
                    record(&mut saved.history, change);
                }
            } else {
                pool.current.slots = pool.state_limit(state);
                pool.current.last_limit = LimitSource::State(state);
                if pool.current.slots < pool.max {
                    pool.changed_at = Some(now);
                }
            }
        }
        Ok(Self {
            pools,
            history: saved.history,
        })
    }

    pub(crate) fn refresh(
        &mut self,
        state: GuardLevel,
        sample: Option<&Sample>,
        floors_sampled: bool,
        now: Instant,
    ) {
        for (name, pool) in &mut self.pools {
            if let Some(change) = pool.refresh(name, state, sample, floors_sampled, now) {
                record(&mut self.history, change);
            }
        }
    }

    pub(crate) fn snapshot(&self) -> SlotSnapshot {
        SlotSnapshot {
            pools: self
                .pools
                .iter()
                .map(|(name, pool)| (name.clone(), pool.current.clone()))
                .collect(),
            history: self.history.clone(),
        }
    }

    pub(crate) fn counts(&self) -> BTreeMap<String, u32> {
        self.pools
            .iter()
            .map(|(name, pool)| (name.clone(), pool.current.slots))
            .collect()
    }

    pub(crate) fn throttle_counts(&self) -> BTreeMap<String, u32> {
        self.pools
            .iter()
            .map(|(name, pool)| {
                let slots = pool
                    .current
                    .active
                    .iter()
                    .map(|rule| pool.metrics[rule].slots)
                    .fold(pool.throttle, u32::min);
                (name.clone(), slots)
            })
            .collect()
    }

    pub(crate) fn history(&self) -> Vec<SlotChange> {
        self.history.iter().cloned().collect()
    }
}

fn trim_history(history: &mut VecDeque<SlotChange>, limit: usize) {
    history.drain(..history.len().saturating_sub(limit));
}

fn record(history: &mut VecDeque<SlotChange>, change: SlotChange) {
    trim_history(history, HISTORY_LIMIT - 1);
    history.push_back(change);
}

pub(crate) fn validate(config: &Config) -> Result<(), ConfigError> {
    compile_pools(config).map(|_| ())
}

fn compile_pools(config: &Config) -> Result<BTreeMap<String, Pool>, ConfigError> {
    let kinds = metric_kinds(config);
    config
        .slot_rules
        .iter()
        .map(|(name, rule)| Ok((name.clone(), Pool::new(name, rule, &kinds, config)?)))
        .collect()
}

struct Pool {
    min: u32,
    max: u32,
    throttle: u32,
    freeze: u32,
    metrics: BTreeMap<String, MetricLimit>,
    current: PoolSnapshot,
    changed_at: Option<Instant>,
    release_spacing: Duration,
}

impl Pool {
    fn new(
        name: &str,
        config: &SlotRule,
        kinds: &BTreeMap<String, MetricKind>,
        timing: &Config,
    ) -> Result<Self, ConfigError> {
        if check_tag(name).is_err() {
            return Err(invalid(format!("invalid slot pool name {name:?}")));
        }
        let min = config.min_slots;
        let max = config.max_slots;
        let throttle = config.throttle_slots.unwrap_or(max);
        let freeze = config.freeze_slots.unwrap_or(min);
        if !(min <= freeze && freeze <= throttle && throttle <= max) {
            return Err(invalid(format!(
                "slot pool {name:?} must satisfy min_slots <= freeze_slots <= throttle_slots <= max_slots"
            )));
        }
        let metrics = config
            .metrics
            .iter()
            .map(|(key, rule)| {
                let limit = MetricLimit::new(
                    name,
                    key,
                    rule,
                    kinds,
                    min..=max,
                    timing.minimum_dwell_seconds,
                )?;
                Ok((key.clone(), limit))
            })
            .collect::<Result<_, ConfigError>>()?;
        Ok(Self {
            min,
            max,
            throttle,
            freeze,
            metrics,
            current: PoolSnapshot {
                slots: max,
                active: BTreeSet::new(),
                last_limit: LimitSource::State(GuardLevel::Ok),
            },
            changed_at: None,
            release_spacing: Duration::from_secs(timing.release_spacing_seconds.into()),
        })
    }

    fn state_limit(&self, state: GuardLevel) -> u32 {
        match state {
            GuardLevel::Ok => self.max,
            GuardLevel::Throttle => self.throttle,
            GuardLevel::Freeze => self.freeze,
        }
    }

    fn refresh(
        &mut self,
        name: &str,
        state: GuardLevel,
        sample: Option<&Sample>,
        floors_sampled: bool,
        now: Instant,
    ) -> Option<SlotChange> {
        let mut may_release = floors_sampled || self.freeze == self.max;
        let mut target = self.state_limit(state);
        let mut source = LimitSource::State(state);
        for (key, rule) in &mut self.metrics {
            let value = reading(sample, &rule.metric).and_then(|value| rule.kind.normalize(value));
            may_release &= value.is_some();
            if rule.update(self.current.active.contains(key), value, now) {
                self.current.active.insert(key.clone());
                if rule.slots < target {
                    target = rule.slots;
                    source = LimitSource::Metric {
                        rule: key.clone(),
                        metric: rule.metric.clone(),
                    };
                }
            } else {
                self.current.active.remove(key);
            }
        }

        let slots = self.current.slots;
        match target.cmp(&slots) {
            Ordering::Less => {
                let reason = source.reason(state, sample);
                self.current.last_limit = source;
                Some(self.set(name, target, reason, now))
            }
            Ordering::Equal => {
                self.current.last_limit = source;
                None
            }
            Ordering::Greater
                if may_release
                    && self.changed_at.is_none_or(|changed| {
                        now.duration_since(changed) >= self.release_spacing
                    }) =>
            {
                let reason = self.current.last_limit.reason(state, sample);
                if slots + 1 == target {
                    self.current.last_limit = source;
                }
                Some(self.set(name, slots + 1, reason, now))
            }
            Ordering::Greater => None,
        }
    }

    fn set(&mut self, name: &str, to: u32, reason: String, now: Instant) -> SlotChange {
        let from = std::mem::replace(&mut self.current.slots, to);
        self.changed_at = Some(now);
        SlotChange {
            pool: name.to_owned(),
            from,
            to,
            reason,
        }
    }
}

struct MetricLimit {
    metric: String,
    kind: MetricKind,
    enter: MetricValue,
    exit: MetricValue,
    slots: u32,
    recover_after: Duration,
    below_since: Option<Instant>,
}

impl MetricLimit {
    fn new(
        pool: &str,
        key: &str,
        rule: &MetricSlotRule,
        kinds: &BTreeMap<String, MetricKind>,
        bounds: std::ops::RangeInclusive<u32>,
        dwell: u32,
    ) -> Result<Self, ConfigError> {
        let error = |detail| invalid(format!("slot_rules.{pool}.metrics.{key}: {detail}"));
        if check_tag(key).is_err() {
            return Err(error("invalid rule name"));
        }
        let kind = *kinds
            .get(&rule.metric)
            .ok_or_else(|| error("unknown metric"))?;
        let enter = kind
            .normalize(rule.enter)
            .ok_or_else(|| error("invalid enter threshold"))?;
        let exit = kind
            .normalize(rule.exit)
            .ok_or_else(|| error("invalid exit threshold"))?;
        if !kind.enters(enter, exit) {
            return Err(error("enter must be at higher pressure than exit"));
        }
        if !bounds.contains(&rule.slots) {
            return Err(error("slots must be between min_slots and max_slots"));
        }
        let recover_after = rule.recover_after_seconds.unwrap_or(dwell);
        if recover_after == 0 {
            return Err(error("recover_after_seconds must be greater than zero"));
        }
        Ok(Self {
            metric: rule.metric.clone(),
            kind,
            enter,
            exit,
            slots: rule.slots,
            recover_after: Duration::from_secs(recover_after.into()),
            below_since: None,
        })
    }

    fn update(&mut self, active: bool, value: Option<MetricValue>, now: Instant) -> bool {
        if !active {
            return value.is_some_and(|value| self.kind.enters(value, self.enter));
        }
        if value.is_some_and(|value| self.kind.exits(value, self.exit)) {
            let since = *self.below_since.get_or_insert(now);
            if now.duration_since(since) < self.recover_after {
                return true;
            }
            self.below_since = None;
            return false;
        }
        self.below_since = None;
        true
    }
}

fn reading(sample: Option<&Sample>, metric: &str) -> Option<MetricValue> {
    match sample?.get(metric)? {
        Reading::Value(value) => Some(*value),
        Reading::Unavailable => None,
    }
}

fn invalid(detail: String) -> ConfigError {
    ConfigError::new("E_GUARD_CONFIG_SLOT_RULE", detail)
}
