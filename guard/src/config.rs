use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use oxidepm_core::validate::{check_app_name, check_tag, MAX_NAME_LEN};
use serde::{Deserialize, Serialize};

use crate::floors::{metric_rules, Thresholds};
use crate::ledger::plan::CleanConfig;
use crate::sample::MetricValue;
use crate::slots;
use crate::usage::{Level, Percent, Threshold};

#[derive(Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub sample_interval_seconds: u32,
    pub hold_sync_interval_ms: u32,
    pub minimum_dwell_seconds: u32,
    pub release_spacing_seconds: u32,
    pub floors: Floors,
    pub mounts: BTreeMap<String, PathBuf>,
    pub space: BTreeMap<String, SpaceConfig>,
    pub usage: BTreeMap<String, UsageConfig>,
    pub tags: BTreeMap<String, Vec<String>>,
    pub slot_rules: BTreeMap<String, SlotRule>,
    pub protected_paths: Vec<PathBuf>,
    pub protected_names: Vec<String>,
    pub ledger: LedgerConfig,
    pub forecast: ForecastConfig,
    pub gate: GateConfig,
    pub retry: BTreeMap<String, RetryConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sample_interval_seconds: 10,
            hold_sync_interval_ms: 500,
            minimum_dwell_seconds: 30,
            release_spacing_seconds: 30,
            floors: Floors::default(),
            mounts: BTreeMap::new(),
            space: BTreeMap::new(),
            usage: BTreeMap::new(),
            tags: BTreeMap::new(),
            slot_rules: BTreeMap::new(),
            protected_paths: Vec::new(),
            protected_names: Vec::new(),
            ledger: LedgerConfig::default(),
            forecast: ForecastConfig::default(),
            gate: GateConfig::default(),
            retry: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UsageConfig {
    pub notify_levels: Vec<Percent>,
    pub stop_writers_level: Option<Percent>,
    pub stop_writers_tag: Option<String>,
    pub critical_level: Percent,
    pub margin_points: Percent,
    pub stale_after_minutes: u32,
    pub reset_hour_utc: Option<u8>,
}

impl Default for UsageConfig {
    fn default() -> Self {
        Self {
            notify_levels: Vec::new(),
            stop_writers_level: None,
            stop_writers_tag: None,
            critical_level: Percent::whole(97),
            margin_points: Percent::whole(3),
            stale_after_minutes: 30,
            reset_hour_utc: None,
        }
    }
}

impl UsageConfig {
    fn validate(&self, label: &str) -> Result<(), ConfigError> {
        let invalid = |detail| {
            Err(ConfigError::new(
                "E_GUARD_CONFIG_USAGE",
                format!("usage.{label}: {detail}"),
            ))
        };
        if check_app_name(label).is_err() {
            return invalid("expected a valid meter name");
        }
        if self.notify_levels.iter().collect::<BTreeSet<_>>().len() != self.notify_levels.len() {
            return invalid("notify levels must be distinct");
        }
        if self.stop_writers_level.is_some() && self.stop_writers_tag.is_none() {
            return invalid("stop_writers_tag is required with stop_writers_level");
        }
        if self
            .stop_writers_tag
            .as_deref()
            .is_some_and(|tag| !valid_tag(tag))
        {
            return invalid("stop_writers_tag must be a valid Guard tag");
        }
        if self.stale_after_minutes == 0 {
            return invalid("stale_after_minutes must be greater than zero");
        }
        if self.reset_hour_utc.is_some_and(|hour| hour > 23) {
            return invalid("reset_hour_utc must be in 0..=23");
        }
        Ok(())
    }

    pub(crate) fn stale_after(&self) -> oxidepm_time::SignedDuration {
        oxidepm_time::SignedDuration::from_mins(i64::from(self.stale_after_minutes))
    }

    pub(crate) fn stop_writers(&self) -> Option<(Percent, &str)> {
        self.stop_writers_level
            .zip(self.stop_writers_tag.as_deref())
    }

    pub(crate) fn thresholds(&self) -> impl Iterator<Item = Threshold> + '_ {
        self.notify_levels
            .iter()
            .map(|&percent| Threshold {
                level: Level::Notify,
                percent,
            })
            .chain(self.stop_writers().map(|(percent, _)| Threshold {
                level: Level::StopWriters,
                percent,
            }))
            .chain(std::iter::once(Threshold {
                level: Level::Critical,
                percent: self.critical_level,
            }))
    }

    pub(crate) fn has_threshold(&self, threshold: Threshold) -> bool {
        match threshold.level {
            Level::Notify => self.notify_levels.binary_search(&threshold.percent).is_ok(),
            Level::StopWriters => self.stop_writers_level == Some(threshold.percent),
            Level::Critical => self.critical_level == threshold.percent,
            Level::Ok | Level::MeterStale => false,
        }
    }
}

pub(crate) const MAX_GATE_LEASE_SECONDS: i64 = 86_400;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GateConfig {
    pub lease_seconds: i64,
    pub aging_seconds_per_slot: i64,
    pub starvation_seconds: i64,
    pub max_queue: i64,
    pub max_queue_per_project: i64,
    pub job_log_bytes: i64,
    pub tick_ms: i64,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            lease_seconds: 7200,
            aging_seconds_per_slot: 60,
            starvation_seconds: 900,
            max_queue: 256,
            max_queue_per_project: 64,
            job_log_bytes: 8 * 1024 * 1024,
            tick_ms: 1000,
        }
    }
}

impl GateConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        let max_u32 = i64::from(u32::MAX);
        for (key, value, max) in [
            ("lease_seconds", self.lease_seconds, MAX_GATE_LEASE_SECONDS),
            (
                "aging_seconds_per_slot",
                self.aging_seconds_per_slot,
                max_u32,
            ),
            ("starvation_seconds", self.starvation_seconds, max_u32),
            ("max_queue", self.max_queue, max_u32),
            ("max_queue_per_project", self.max_queue_per_project, max_u32),
            ("job_log_bytes", self.job_log_bytes, i64::MAX),
            ("tick_ms", self.tick_ms, max_u32),
        ] {
            if !(1..=max).contains(&value) {
                return Err(ConfigError::new(
                    "E_GUARD_CONFIG_GATE",
                    format!("gate.{key} must be in 1..={max}"),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetryConfig {
    pub max_attempts: i64,
    pub backoff_seconds: i64,
    pub backoff_max_seconds: i64,
    pub jitter_percent: i64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            backoff_seconds: 30,
            backoff_max_seconds: 300,
            jitter_percent: 20,
        }
    }
}

impl RetryConfig {
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        let max_seconds = i64::from(u32::MAX);
        for (key, value, min, max) in [
            ("max_attempts", self.max_attempts, 2, 10),
            ("backoff_seconds", self.backoff_seconds, 1, max_seconds),
            (
                "backoff_max_seconds",
                self.backoff_max_seconds,
                1,
                max_seconds,
            ),
            ("jitter_percent", self.jitter_percent, 0, 50),
        ] {
            if !(min..=max).contains(&value) {
                return Err(ConfigError::new(
                    "E_GUARD_CONFIG_RETRY",
                    format!("retry {key} must be in {min}..={max}"),
                ));
            }
        }
        Ok(())
    }
}

/// The most distinct lane roots the installed read grant can list beside Guard's own entries.
pub const MAX_LEDGER_ROOTS: usize = 26;

#[derive(Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LedgerConfig {
    pub tick_seconds: u32,
    pub max_entries_per_tick: u32,
    pub max_millis_per_tick: u32,
    pub rescan_interval_seconds: u32,
    pub lanes: BTreeMap<String, LaneConfig>,
    pub orphans: OrphanConfig,
    pub clean: Option<CleanConfig>,
    pub leftovers: ReclaimConfig,
}

impl Default for LedgerConfig {
    fn default() -> Self {
        Self {
            tick_seconds: 5,
            max_entries_per_tick: 500,
            max_millis_per_tick: 200,
            rescan_interval_seconds: 3600,
            lanes: BTreeMap::new(),
            orphans: OrphanConfig::default(),
            clean: None,
            leftovers: ReclaimConfig::default(),
        }
    }
}

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrphanConfig {
    pub parents: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReclaimConfig {
    pub min_age_days: u32,
}

impl Default for ReclaimConfig {
    fn default() -> Self {
        Self { min_age_days: 7 }
    }
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneConfig {
    pub roots: Vec<PathBuf>,
    pub mount: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ForecastConfig {
    pub interval_seconds: u32,
    pub window_hours: u32,
    pub retain_days: u32,
}

impl Default for ForecastConfig {
    fn default() -> Self {
        Self {
            interval_seconds: 300,
            window_hours: 24,
            retain_days: 7,
        }
    }
}

impl ForecastConfig {
    fn validate(self) -> Result<(), ConfigError> {
        let detail = if !(1..=3600).contains(&self.interval_seconds) {
            "forecast.interval_seconds must be between 1 and 3600"
        } else if !(1..=7).contains(&self.retain_days) {
            "forecast.retain_days must be between 1 and 7"
        } else if !(1..=self.retain_days * 24).contains(&self.window_hours) {
            "forecast.window_hours must be positive and fit within forecast.retain_days"
        } else {
            return Ok(());
        };
        Err(ConfigError::new("E_GUARD_CONFIG_FORECAST", detail))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpaceConfig {
    pub mount: String,
    pub uuid: String,
    pub unallocated_min_bytes: u64,
    pub metadata_used_max_percent: f64,
}

impl Default for SpaceConfig {
    fn default() -> Self {
        Self {
            mount: String::new(),
            uuid: String::new(),
            unallocated_min_bytes: 5 * (1 << 30),
            metadata_used_max_percent: 80.0,
        }
    }
}

pub(crate) fn valid_filesystem_uuid(uuid: &str) -> bool {
    uuid.len() == 36
        && uuid.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

impl SpaceConfig {
    fn validate(&self, name: &str, mounts: &BTreeMap<String, PathBuf>) -> Result<(), ConfigError> {
        let invalid = |detail| ConfigError::new("E_GUARD_CONFIG_SPACE", detail);
        if check_tag(name).is_err() {
            return Err(invalid(format!("invalid space name {name:?}")));
        }
        if self.uuid.is_empty() {
            return Err(invalid(format!("space.{name}.uuid is required")));
        }
        if !valid_filesystem_uuid(&self.uuid) {
            return Err(invalid(format!(
                "space.{name}.uuid must be a filesystem UUID"
            )));
        }
        if !mounts.contains_key(&self.mount) {
            return Err(invalid(format!(
                "space.{name}.mount needs a configured mount"
            )));
        }
        if self.unallocated_min_bytes == 0 {
            return Err(invalid(format!(
                "space.{name}.unallocated_min_bytes must be positive"
            )));
        }
        if !(self.metadata_used_max_percent > 0.0 && self.metadata_used_max_percent <= 100.0) {
            return Err(invalid(format!(
                "space.{name}.metadata_used_max_percent must be greater than 0 and at most 100"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Floors {
    pub load_1m_max: Option<f64>,
    pub ram_available_min_bytes: Option<u64>,
    pub swap_used_max_bytes: Option<u64>,
    pub disk_free_min_bytes: BTreeMap<String, u64>,
    pub thresholds: BTreeMap<String, Thresholds>,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotRule {
    pub min_slots: u32,
    pub max_slots: u32,
    pub throttle_slots: Option<u32>,
    pub freeze_slots: Option<u32>,
    #[serde(default)]
    pub metrics: BTreeMap<String, MetricSlotRule>,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricSlotRule {
    pub metric: String,
    pub enter: MetricValue,
    pub exit: MetricValue,
    pub slots: u32,
    pub recover_after_seconds: Option<u32>,
}

#[derive(Debug)]
pub struct ConfigError {
    code: &'static str,
    detail: String,
}

impl ConfigError {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    pub fn load(state_dir: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(state_dir.join("config.toml")) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(ConfigError::new(
                "E_GUARD_CONFIG_IO",
                format!("could not read config.toml: {error}"),
            )),
        }
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut config: Self = toml::from_str(text).map_err(|error| {
            // Distinguish invalid settings tables from other TOML errors.
            if let Ok(config) = toml::from_str::<toml::Table>(text) {
                if let Some(usage) = config.get("usage") {
                    if let Err(error) = usage.clone().try_into::<BTreeMap<String, UsageConfig>>() {
                        return ConfigError::new("E_GUARD_CONFIG_USAGE", error.message());
                    }
                }
                if let Some(clean) = config.get("ledger").and_then(|ledger| ledger.get("clean")) {
                    if let Err(error) = clean.clone().try_into::<CleanConfig>() {
                        return ConfigError::new("E_GUARD_CONFIG_CLEAN", error.message());
                    }
                }
                if let Some(forecast) = config.get("forecast") {
                    if let Err(error) = forecast.clone().try_into::<ForecastConfig>() {
                        return ConfigError::new("E_GUARD_CONFIG_FORECAST", error.message());
                    }
                }
            }
            ConfigError::new("E_GUARD_CONFIG_TOML", error.message())
        })?;
        config.validate()?;
        for meter in config.usage.values_mut() {
            meter.notify_levels.sort_unstable();
        }
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        for (name, interval) in [
            ("sample_interval_seconds", self.sample_interval_seconds),
            ("hold_sync_interval_ms", self.hold_sync_interval_ms),
            ("minimum_dwell_seconds", self.minimum_dwell_seconds),
            ("release_spacing_seconds", self.release_spacing_seconds),
        ] {
            if interval == 0 {
                return Err(ConfigError::new(
                    "E_GUARD_CONFIG_TIMING",
                    format!("{name} must be greater than zero"),
                ));
            }
        }

        if self
            .floors
            .load_1m_max
            .is_some_and(|load| !load.is_finite() || load <= 0.0)
        {
            return Err(ConfigError::new(
                "E_GUARD_CONFIG_LOAD",
                "floors.load_1m_max must be finite and greater than zero",
            ));
        }
        if self.floors.ram_available_min_bytes == Some(0) {
            return Err(ConfigError::new(
                "E_GUARD_CONFIG_RAM",
                "floors.ram_available_min_bytes must be greater than zero",
            ));
        }

        for (name, path) in &self.mounts {
            if check_tag(name).is_err() || !valid_path(path) {
                return Err(ConfigError::new(
                    "E_GUARD_CONFIG_MOUNT",
                    format!("mount {name:?} needs a valid name and an absolute path without '..' or control characters"),
                ));
            }
        }
        for (mount, bytes) in &self.floors.disk_free_min_bytes {
            if *bytes == 0 || !self.mounts.contains_key(mount) {
                return Err(ConfigError::new(
                    "E_GUARD_CONFIG_DISK",
                    format!("disk floor for {mount:?} needs a configured mount and a positive byte count"),
                ));
            }
        }
        for (name, settings) in &self.space {
            settings.validate(name, &self.mounts)?;
        }
        for (label, settings) in &self.usage {
            settings.validate(label)?;
        }
        metric_rules(self)?;

        for (app, tags) in &self.tags {
            if check_app_name(app).is_err() {
                return Err(ConfigError::new(
                    "E_GUARD_CONFIG_TAG",
                    format!("invalid app name {app:?} in tags"),
                ));
            }
            let mut seen = BTreeSet::new();
            for tag in tags {
                if !valid_tag(tag) || !seen.insert(tag) {
                    return Err(ConfigError::new(
                        "E_GUARD_CONFIG_TAG",
                        format!("invalid or repeated tag {tag:?} for {app:?}"),
                    ));
                }
            }
        }

        slots::validate(self)?;
        self.ledger.validate(&self.mounts)?;
        self.forecast.validate()?;
        self.gate.validate()?;
        for (name, policy) in &self.retry {
            check_tag(name).map_err(|_| {
                ConfigError::new("E_GUARD_CONFIG_RETRY", "retry policy needs a valid name")
            })?;
            policy.validate()?;
        }
        for path in &self.protected_paths {
            if !valid_path(path) {
                return Err(ConfigError::new(
                    "E_GUARD_CONFIG_PROTECTED_PATH",
                    format!("protected path {path:?} must be absolute and contain no '..' or control characters"),
                ));
            }
        }
        for name in &self.protected_names {
            if name.is_empty()
                || matches!(name.as_str(), "." | "..")
                || name.contains('/')
                || name.chars().any(char::is_control)
                || name.len() > 255
            {
                return Err(ConfigError::new(
                    "E_GUARD_CONFIG_PROTECTED_NAME",
                    format!("protected name {name:?} must be a single directory entry name"),
                ));
            }
        }
        Ok(())
    }
}

impl LedgerConfig {
    /// Every configured root, in lane order.
    pub fn roots(&self) -> Vec<&Path> {
        self.lanes
            .values()
            .flat_map(|lane| lane.roots.iter().map(PathBuf::as_path))
            .collect()
    }

    pub fn read_paths(&self) -> Vec<&Path> {
        let mut paths = self.roots();
        for parent in &self.orphans.parents {
            if !paths.contains(&parent.as_path()) {
                paths.push(parent);
            }
        }
        paths
    }

    fn validate(&self, mounts: &BTreeMap<String, PathBuf>) -> Result<(), ConfigError> {
        if let Some(policy) = &self.clean {
            let homes = owner_home_dirs(None)?;
            policy.validate_homes(&homes)?;
        }
        let fail = |detail: String| Err(ConfigError::new("E_GUARD_CONFIG_LEDGER", detail));
        for (name, value) in [
            ("tick_seconds", self.tick_seconds),
            ("max_entries_per_tick", self.max_entries_per_tick),
            ("max_millis_per_tick", self.max_millis_per_tick),
            ("rescan_interval_seconds", self.rescan_interval_seconds),
        ] {
            if value == 0 {
                return fail(format!("ledger.{name} must be greater than zero"));
            }
        }
        for (name, lane) in &self.lanes {
            if check_tag(name).is_err() {
                return fail(format!("lane name {name:?} is not valid"));
            }
            if lane.roots.is_empty() {
                return fail(format!("lane {name:?} needs at least one root"));
            }
            if let Some(mount) = &lane.mount {
                if !mounts.contains_key(mount) {
                    return fail(format!("lane {name:?} names an unknown mount {mount:?}"));
                }
            }
        }
        let roots = self.roots();
        if roots.len() > MAX_LEDGER_ROOTS {
            return fail(format!(
                "at most {MAX_LEDGER_ROOTS} lane roots fit in the read grant"
            ));
        }
        for (index, root) in roots.iter().enumerate() {
            if !valid_ledger_root(root) {
                return fail(format!(
                    "lane root {root:?} must be an absolute directory path below the file system root, without '..' or control characters"
                ));
            }
            for other in &roots[index + 1..] {
                if root.starts_with(other) || other.starts_with(root) {
                    return fail(format!(
                        "lane roots {root:?} and {other:?} are the same or nested, which would count files twice"
                    ));
                }
            }
        }
        let mut parents = BTreeSet::new();
        for parent in &self.orphans.parents {
            if !valid_ledger_root(parent) || !parents.insert(parent.as_path()) {
                return Err(ConfigError::new(
                    "E_GUARD_CONFIG_ORPHANS",
                    format!("orphan parent {parent:?} must be a distinct absolute directory path below the file system root, without '..' or control characters"),
                ));
            }
        }
        if self.read_paths().len() > MAX_LEDGER_ROOTS {
            return Err(ConfigError::new(
                "E_GUARD_CONFIG_ORPHANS",
                format!("at most {MAX_LEDGER_ROOTS} lane roots and orphan parents fit in the read grant"),
            ));
        }
        Ok(())
    }
}

fn valid_ledger_root(path: &Path) -> bool {
    valid_path(path)
        && path.parent().is_some()
        && path.as_os_str().len() <= 512
        && !path.starts_with("/proc")
}

pub(crate) fn valid_tag(tag: &str) -> bool {
    tag.len() <= MAX_NAME_LEN && tag.split(':').all(|part| check_tag(part).is_ok())
}

pub fn valid_path(path: &Path) -> bool {
    path.is_absolute()
        && !path.components().any(|part| part == Component::ParentDir)
        && !path.to_string_lossy().chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_error(text: &str, code: &str) {
        let error = Config::parse(text).unwrap_err();
        assert_eq!(error.code, code, "{error}");
    }

    #[test]
    fn missing_and_empty_config_use_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Config::load(dir.path()).unwrap(), Config::default());
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn reads_all_config_sections() {
        let config = Config::parse(
            r#"
            protected_paths = ["/srv/build/evidence"]
            [floors]
            load_1m_max = 8.0
            ram_available_min_bytes = 1024
            swap_used_max_bytes = 0
            [floors.disk_free_min_bytes]
            scratch = 4096
            [mounts]
            scratch = "/srv/build"
            [tags]
            builder = ["build", "agent:build"]
            [slot_rules.build]
            min_slots = 0
            max_slots = 4
            throttle_slots = 2
            freeze_slots = 0
            "#,
        )
        .unwrap();
        assert_eq!(config.floors.load_1m_max, Some(8.0));
        assert_eq!(config.floors.ram_available_min_bytes, Some(1024));
        assert_eq!(config.floors.swap_used_max_bytes, Some(0));
        assert_eq!(config.floors.disk_free_min_bytes["scratch"], 4096);
        assert_eq!(config.mounts["scratch"], Path::new("/srv/build"));
        assert_eq!(config.tags["builder"], ["build", "agent:build"]);
        assert_eq!(config.slot_rules["build"].throttle_slots, Some(2));
        assert_eq!(config.protected_paths, [Path::new("/srv/build/evidence")]);
    }

    #[test]
    fn names_config_read_errors() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("config.toml")).unwrap();
        let error = Config::load(dir.path()).unwrap_err();
        assert_eq!(error.code, "E_GUARD_CONFIG_IO");
    }

    #[test]
    fn refuses_bad_toml_and_unknown_fields() {
        for text in [
            "[floors",
            "[floors]\nswap_used_max_bytes = -1",
            "[floors]\nload_max = 8.0",
            "[slot_rules.build]\nmin_slots = 0",
            "unexpected = true",
        ] {
            assert_error(text, "E_GUARD_CONFIG_TOML");
        }
    }

    #[test]
    fn refuses_a_nonpositive_or_nonfinite_load_threshold() {
        for value in ["0.0", "-1.0", "inf", "nan"] {
            assert_error(
                &format!("[floors]\nload_1m_max = {value}"),
                "E_GUARD_CONFIG_LOAD",
            );
        }
    }

    #[test]
    fn refuses_a_zero_ram_floor() {
        assert_error(
            "[floors]\nram_available_min_bytes = 0",
            "E_GUARD_CONFIG_RAM",
        );
    }

    #[test]
    fn requires_positive_sampling_and_transition_intervals() {
        for key in [
            "sample_interval_seconds",
            "hold_sync_interval_ms",
            "minimum_dwell_seconds",
            "release_spacing_seconds",
        ] {
            assert_error(&format!("{key} = 0"), "E_GUARD_CONFIG_TIMING");
        }
        let config = Config::default();
        assert_eq!(config.sample_interval_seconds, 10);
        assert_eq!(config.minimum_dwell_seconds, 30);
        assert_eq!(config.release_spacing_seconds, 30);
    }

    #[test]
    fn reads_gate_settings_and_defaults() {
        let defaults = Config::parse("").unwrap();
        let explicit = Config::parse(
            "[gate]\nlease_seconds = 7200\naging_seconds_per_slot = 60\nstarvation_seconds = 900\nmax_queue = 256\nmax_queue_per_project = 64\njob_log_bytes = 8388608\ntick_ms = 1000\n",
        )
        .unwrap();
        assert_eq!(explicit, defaults);
        assert_ne!(
            Config::parse("[gate]\nlease_seconds = 1\n").unwrap(),
            defaults
        );
    }

    #[test]
    fn refuses_out_of_range_gate_settings() {
        for (key, too_large) in [
            ("lease_seconds", Some(86_401_i64)),
            ("aging_seconds_per_slot", Some(4_294_967_296)),
            ("starvation_seconds", Some(4_294_967_296)),
            ("max_queue", Some(4_294_967_296)),
            ("max_queue_per_project", Some(4_294_967_296)),
            ("job_log_bytes", None),
            ("tick_ms", Some(4_294_967_296)),
        ] {
            for value in [-1, 0].into_iter().chain(too_large) {
                assert_error(&format!("[gate]\n{key} = {value}"), "E_GUARD_CONFIG_GATE");
            }
        }
        assert_error("[gate]\nunknown = 1", "E_GUARD_CONFIG_TOML");
    }

    #[test]
    fn reads_retry_policy_defaults_and_limits() {
        let defaults = Config::parse("[retry.engine]").unwrap();
        let explicit = Config::parse(
            "[retry.engine]\nmax_attempts = 4\nbackoff_seconds = 30\nbackoff_max_seconds = 300\njitter_percent = 20",
        )
        .unwrap();
        assert_eq!(defaults, explicit);
        for (key, value) in [
            ("max_attempts", 1),
            ("max_attempts", 11),
            ("backoff_seconds", 0),
            ("backoff_max_seconds", 0),
            ("jitter_percent", 51),
        ] {
            assert_error(
                &format!("[retry.engine]\n{key} = {value}"),
                "E_GUARD_CONFIG_RETRY",
            );
        }
        assert_error("[retry.'bad name']", "E_GUARD_CONFIG_RETRY");
    }

    #[test]
    fn validates_threshold_metrics_units_and_order() {
        let thresholds = "[floors.thresholds.load_1m]\nwarn_exit = 6\nwarn_enter = 8\nfreeze_exit = 9\nfreeze_enter = 10\n";
        assert!(Config::parse(thresholds).is_ok());
        assert!(Config::parse(
            r#"
            [mounts]
            scratch = "/"
            [floors.thresholds."disk_free_bytes.scratch"]
            warn_exit = 12
            warn_enter = 10
            freeze_exit = 9
            freeze_enter = 8
            "#,
        )
        .is_ok());

        for invalid in [
            thresholds.replace("load_1m", "missing"),
            thresholds.replace("warn_exit = 6", "warn_exit = 8"),
            thresholds.replace("freeze_exit = 9", "freeze_exit = 7"),
            thresholds.replace("freeze_enter = 10", "freeze_enter = inf"),
            thresholds
                .replace("load_1m", "psi_cpu_some_avg10")
                .replace("freeze_enter = 10", "freeze_enter = 101"),
            thresholds
                .replace("load_1m", "swap_used_bytes")
                .replace("warn_exit = 6", "warn_exit = 6.5"),
            format!("[floors]\nload_1m_max = 10.0\n{thresholds}"),
        ] {
            assert_error(&invalid, "E_GUARD_CONFIG_THRESHOLDS");
        }
    }

    #[test]
    fn refuses_invalid_mounts() {
        for mount in [
            "scratch = 'relative'",
            "scratch = '/srv/../scratch'",
            "'bad name' = '/srv/scratch'",
        ] {
            assert_error(&format!("[mounts]\n{mount}"), "E_GUARD_CONFIG_MOUNT");
        }
    }

    #[test]
    fn refuses_a_zero_disk_floor_or_an_unknown_mount() {
        for text in [
            "[floors.disk_free_min_bytes]\nscratch = 0\n[mounts]\nscratch = '/srv'",
            "[floors.disk_free_min_bytes]\nscratch = 1024",
        ] {
            assert_error(text, "E_GUARD_CONFIG_DISK");
        }
    }

    #[test]
    fn refuses_invalid_app_names_tags_and_duplicate_tags() {
        for tags in [
            "all = ['build']",
            "builder = ['@build']",
            "builder = ['agent:']",
            "builder = ['build', 'build']",
        ] {
            assert_error(&format!("[tags]\n{tags}"), "E_GUARD_CONFIG_TAG");
        }
    }

    #[test]
    fn refuses_invalid_slot_bounds_and_counts() {
        for rule in [
            "[slot_rules.build]\nmin_slots = 4\nmax_slots = 2",
            "[slot_rules.build]\nmin_slots = 1\nmax_slots = 4\nfreeze_slots = 0",
            "[slot_rules.build]\nmin_slots = 0\nmax_slots = 4\nthrottle_slots = 5",
            "[slot_rules.build]\nmin_slots = 0\nmax_slots = 4\nthrottle_slots = 1\nfreeze_slots = 2",
            "[slot_rules.'bad name']\nmin_slots = 0\nmax_slots = 4",
        ] {
            assert_error(rule, "E_GUARD_CONFIG_SLOT_RULE");
        }
    }

    #[test]
    fn refuses_invalid_protected_paths() {
        for path in ["relative", "/srv/../evidence", ""] {
            assert_error(
                &format!("protected_paths = ['{path}']"),
                "E_GUARD_CONFIG_PROTECTED_PATH",
            );
        }
    }

    #[test]
    fn reads_ledger_lanes_and_defaults() {
        let config = Config::parse(
            "[ledger.lanes.build]\nroots = ['/srv/lanes/a', '/srv/lanes/a-target']\n",
        )
        .unwrap();
        assert_eq!(config.ledger.tick_seconds, 5);
        assert_eq!(config.ledger.max_entries_per_tick, 500);
        assert_eq!(config.ledger.roots().len(), 2);
        assert_eq!(Config::parse("").unwrap().ledger, LedgerConfig::default());
    }

    #[test]
    fn reads_forecast_settings_and_lane_mounts() {
        let config = Config::parse(
            "[forecast]\ninterval_seconds = 120\nwindow_hours = 12\nretain_days = 2\n\
             [mounts]\nscratch = '/srv'\n\
             [ledger.lanes.build]\nroots = ['/srv/build']\nmount = 'scratch'\n",
        )
        .unwrap();
        assert_eq!(
            config.forecast,
            ForecastConfig {
                interval_seconds: 120,
                window_hours: 12,
                retain_days: 2,
            }
        );
        assert_eq!(
            config.ledger.lanes["build"].mount.as_deref(),
            Some("scratch")
        );
        assert_eq!(
            Config::parse("").unwrap().forecast,
            ForecastConfig::default()
        );
    }

    #[test]
    fn names_invalid_forecast_settings() {
        for settings in [
            "interval_seconds = 0",
            "interval_seconds = -1",
            "interval_seconds = 3601",
            "window_hours = 0",
            "window_hours = 25\nretain_days = 1",
            "retain_days = 0",
            "retain_days = 8",
            "unknown = 1",
        ] {
            assert_error(
                &format!("[forecast]\n{settings}"),
                "E_GUARD_CONFIG_FORECAST",
            );
        }
        assert_error(
            "[ledger.lanes.build]\nroots = ['/srv/build']\nmount = 'missing'\n",
            "E_GUARD_CONFIG_LEDGER",
        );
    }

    #[test]
    fn refuses_invalid_ledger_settings() {
        for text in [
            "[ledger]\ntick_seconds = 0",
            "[ledger]\nmax_entries_per_tick = 0",
            "[ledger.lanes.build]\nroots = []",
            "[ledger.lanes.build]\nroots = ['relative']",
            "[ledger.lanes.build]\nroots = ['/srv/../etc']",
            "[ledger.lanes.build]\nroots = ['/']",
            "[ledger.lanes.'bad name']\nroots = ['/srv/a']",
            "[ledger.lanes.a]\nroots = ['/srv/x']\n[ledger.lanes.b]\nroots = ['/srv/x/y']",
            "[ledger.lanes.a]\nroots = ['/srv/x', '/srv/x/']",
        ] {
            assert_error(text, "E_GUARD_CONFIG_LEDGER");
        }
        assert_error(
            "[ledger.lanes.a]\nroots = ['/srv/x']\nunknown = 1",
            "E_GUARD_CONFIG_TOML",
        );
        let many: Vec<String> = (0..27).map(|i| format!("'/srv/r{i}'")).collect();
        assert_error(
            &format!("[ledger.lanes.a]\nroots = [{}]", many.join(",")),
            "E_GUARD_CONFIG_LEDGER",
        );
    }

    #[test]
    fn owner_home_dirs_collects_passwd_env_and_oxidepm_homes() {
        let passwd = Some(PathBuf::from("/home/team/alice"));
        let env_home = Some(PathBuf::from("/mnt/work/users/alice"));
        let oxidepm_home = PathBuf::from("/var/lib/oxidepm");
        let homes = owner_home_dirs_from(
            passwd.clone(),
            env_home.clone(),
            Some(&oxidepm_home),
            Some(oxidepm_home.clone()),
        )
        .unwrap();
        assert_eq!(
            homes,
            vec![
                PathBuf::from("/home/team/alice"),
                PathBuf::from("/mnt/work/users/alice"),
                PathBuf::from("/var/lib/oxidepm"),
            ]
        );
        let fallback = owner_home_dirs_from(None, env_home, None, None).unwrap();
        assert_eq!(fallback, vec![PathBuf::from("/mnt/work/users/alice")]);
        assert!(owner_home_dirs_from(None, None, None, None).is_err());
    }
}

/// Resolve the real user home directory from the account database with fallback to `$HOME`,
/// plus any configured OxidePM home, so cleanup guards protect both even when they differ.
pub fn owner_home_dirs(extra: Option<&Path>) -> Result<Vec<PathBuf>, ConfigError> {
    owner_home_dirs_from(
        passwd_home(),
        std::env::home_dir(),
        extra,
        std::env::var_os("OXIDEPM_HOME").map(PathBuf::from),
    )
}

fn owner_home_dirs_from(
    passwd: Option<PathBuf>,
    env_home: Option<PathBuf>,
    extra: Option<&Path>,
    oxidepm_env: Option<PathBuf>,
) -> Result<Vec<PathBuf>, ConfigError> {
    let mut homes = Vec::new();
    for candidate in [
        passwd,
        env_home,
        extra.map(Path::to_path_buf),
        oxidepm_env,
    ]
    .into_iter()
    .flatten()
    {
        if valid_path(&candidate) && candidate.parent().is_some() && !homes.contains(&candidate) {
            homes.push(candidate);
        }
    }
    if homes.is_empty() {
        return Err(ConfigError::new(
            "E_GUARD_CONFIG_CLEAN",
            "could not identify the owner's home directory",
        ));
    }
    Ok(homes)
}

fn passwd_home() -> Option<PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: `geteuid`, `sysconf`, and `getpwuid_r` are POSIX thread-safe calls operating on our owned buffer.
    unsafe {
        let uid = libc::geteuid();
        let mut size = match libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) {
            n if n > 0 => n as usize,
            _ => 16 * 1024,
        };
        loop {
            let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
            let mut buf = vec![0u8; size];
            let mut result = std::ptr::null_mut();
            let rc = libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            );
            if rc == libc::ERANGE && size < 1024 * 1024 {
                size *= 2;
                continue;
            }
            if rc != 0 || result.is_null() {
                return None;
            }
            let dir = pwd.assume_init().pw_dir;
            if dir.is_null() {
                return None;
            }
            let bytes = CStr::from_ptr(dir).to_bytes();
            if bytes.is_empty() {
                return None;
            }
            return Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)));
        }
    }
}
