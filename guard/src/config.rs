use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use oxidepm_core::validate::{check_app_name, check_tag, MAX_NAME_LEN};
use serde::Deserialize;

use crate::floors::{metric_rules, Thresholds};

#[derive(Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub sample_interval_seconds: u32,
    pub minimum_dwell_seconds: u32,
    pub release_spacing_seconds: u32,
    pub floors: Floors,
    pub mounts: BTreeMap<String, PathBuf>,
    pub tags: BTreeMap<String, Vec<String>>,
    pub slot_rules: BTreeMap<String, SlotRule>,
    pub protected_paths: Vec<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sample_interval_seconds: 10,
            minimum_dwell_seconds: 30,
            release_spacing_seconds: 30,
            floors: Floors::default(),
            mounts: BTreeMap::new(),
            tags: BTreeMap::new(),
            slot_rules: BTreeMap::new(),
            protected_paths: Vec::new(),
        }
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
        let config: Self = toml::from_str(text)
            .map_err(|error| ConfigError::new("E_GUARD_CONFIG_TOML", error.message()))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        for (name, seconds) in [
            ("sample_interval_seconds", self.sample_interval_seconds),
            ("minimum_dwell_seconds", self.minimum_dwell_seconds),
            ("release_spacing_seconds", self.release_spacing_seconds),
        ] {
            if seconds == 0 {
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
                if tag.len() > MAX_NAME_LEN
                    || tag.split(':').any(|part| check_tag(part).is_err())
                    || !seen.insert(tag)
                {
                    return Err(ConfigError::new(
                        "E_GUARD_CONFIG_TAG",
                        format!("invalid or repeated tag {tag:?} for {app:?}"),
                    ));
                }
            }
        }

        for (pool, rule) in &self.slot_rules {
            rule.validate(pool)?;
        }
        for path in &self.protected_paths {
            if !valid_path(path) {
                return Err(ConfigError::new(
                    "E_GUARD_CONFIG_PROTECTED_PATH",
                    format!("protected path {path:?} must be absolute and contain no '..' or control characters"),
                ));
            }
        }
        Ok(())
    }
}

impl SlotRule {
    fn validate(&self, pool: &str) -> Result<(), ConfigError> {
        if check_tag(pool).is_err() {
            return Err(ConfigError::new(
                "E_GUARD_CONFIG_SLOT_RULE",
                format!("invalid slot pool name {pool:?}"),
            ));
        }
        let throttle = self.throttle_slots.unwrap_or(self.max_slots);
        let freeze = self.freeze_slots.unwrap_or(self.min_slots);
        if !(self.min_slots <= freeze && freeze <= throttle && throttle <= self.max_slots) {
            return Err(ConfigError::new(
                "E_GUARD_CONFIG_SLOT_RULE",
                format!("slot pool {pool:?} must satisfy min_slots <= freeze_slots <= throttle_slots <= max_slots"),
            ));
        }
        Ok(())
    }
}

fn valid_path(path: &Path) -> bool {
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
}
