use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

use serde::Deserialize;

use crate::delta::Policy;
use crate::rules::logpat::{PackConfig, PackRule, RuleConfig};

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub poll_interval_secs: u32,
    pub debounce_ms: u32,
    pub rate_limit_secs: u32,
    pub value_step: u64,
    pub wrong_suppress_secs: u32,
    pub wrong_lowers_severity: bool,
    pub rules: Rules,
    pub outputs: OutputConfig,
    pub log_rules: Vec<RuleConfig>,
    pub log_pack: BTreeMap<PackRule, PackConfig>,
    pub login_breaker: Option<BreakerConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            poll_interval_secs: 60,
            debounce_ms: 5_000,
            rate_limit_secs: 300,
            value_step: 1,
            wrong_suppress_secs: 86_400,
            wrong_lowers_severity: true,
            rules: Rules::default(),
            outputs: OutputConfig::default(),
            log_rules: Vec::new(),
            log_pack: BTreeMap::new(),
            login_breaker: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BreakerConfig {
    pub apps: BTreeSet<String>,
    pub count: usize,
    pub window_minutes: u64,
    pub hold_secs: u64,
}

impl Config {
    pub fn load(state: &Path) -> io::Result<Self> {
        let text = match fs::read_to_string(state.join("config.toml")) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> io::Result<Self> {
        let config: Self = toml::from_str(text).map_err(io::Error::other)?;
        if config.poll_interval_secs == 0 || config.value_step == 0 {
            return Err(io::Error::other(
                "poll_interval_secs and value_step must be positive",
            ));
        }
        if !(60..=604_800).contains(&config.wrong_suppress_secs) {
            return Err(io::Error::other(
                "wrong_suppress_secs must be between 60 and 604800",
            ));
        }
        for (name, rule) in [
            ("stuck", &config.rules.stuck),
            ("tree_cpu", &config.rules.tree_cpu),
            ("tree_ram", &config.rules.tree_ram),
            ("memory_limit_near", &config.rules.memory_limit_near),
            ("stale_heartbeat", &config.rules.stale_heartbeat),
            ("load", &config.rules.load),
            ("swap", &config.rules.swap),
        ] {
            if rule.threshold == Some(0) {
                return Err(io::Error::other(format!(
                    "rules.{name}.threshold must be positive"
                )));
            }
        }
        for (name, rule) in [
            ("memory_limit_near", &config.rules.memory_limit_near),
            ("swap", &config.rules.swap),
        ] {
            if rule.threshold.is_some_and(|value| value > 100) {
                return Err(io::Error::other(format!(
                    "rules.{name}.threshold must be at most 100"
                )));
            }
        }
        if config
            .rules
            .stale_heartbeat
            .threshold
            .is_some_and(|value| value > u64::from(u32::MAX))
        {
            return Err(io::Error::other(
                "rules.stale_heartbeat.threshold is too large",
            ));
        }
        if config.rules.keyring.interval_secs < 10 {
            return Err(io::Error::other(
                "rules.keyring.interval_secs must be at least 10",
            ));
        }
        if let Some(hook) = &config.rules.keyring.unlock_hook {
            hook.validate()?;
        }
        config.rules.disk.validate()?;
        config.outputs.validate()?;
        Ok(config)
    }

    pub fn policy(&self) -> Policy {
        Policy {
            debounce_ms: u64::from(self.debounce_ms),
            rate_limit_ms: u64::from(self.rate_limit_secs) * 1_000,
            value_step: self.value_step,
            wrong_suppress_ms: u64::from(self.wrong_suppress_secs) * 1_000,
            wrong_lowers_severity: self.wrong_lowers_severity,
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    pub spool_keep: usize,
    pub spool_rate_per_kind_per_min: usize,
    pub bar_top_items: usize,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            spool_keep: 512,
            spool_rate_per_kind_per_min: 6,
            bar_top_items: 5,
        }
    }
}

impl OutputConfig {
    fn validate(self) -> io::Result<()> {
        for (name, value, min, max) in [
            ("spool_keep", self.spool_keep, 16, 4096),
            (
                "spool_rate_per_kind_per_min",
                self.spool_rate_per_kind_per_min,
                1,
                60,
            ),
            ("bar_top_items", self.bar_top_items, 1, 20),
        ] {
            if !(min..=max).contains(&value) {
                return Err(io::Error::other(format!(
                    "outputs.{name} must be between {min} and {max}"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    pub crash_loop: Switch,
    pub stuck: Rule,
    pub tree_cpu: Rule,
    pub tree_ram: Rule,
    pub memory_limit_near: Rule,
    pub unhealthy: Switch,
    pub held: Switch,
    pub stale_heartbeat: Rule,
    pub load: Rule,
    pub swap: Rule,
    pub disk: DiskRule,
    pub keyring: KeyringRule,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeyringRule {
    pub enabled: bool,
    pub interval_secs: u32,
    pub unlock_hook: Option<UnlockHookConfig>,
}

impl Default for KeyringRule {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 60,
            unlock_hook: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnlockHookConfig {
    pub(crate) name: String,
    #[serde(default = "unlock_hook_ttl")]
    pub(crate) ttl_secs: u64,
}

fn unlock_hook_ttl() -> u64 {
    600
}

impl UnlockHookConfig {
    fn validate(&self) -> io::Result<()> {
        if !(1..=32).contains(&self.name.len())
            || !self
                .name
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        {
            return Err(io::Error::other(
                "rules.keyring.unlock_hook.name needs 1 to 32 lowercase ASCII letters, digits or hyphens",
            ));
        }
        if !(60..=3600).contains(&self.ttl_secs) {
            return Err(io::Error::other(
                "rules.keyring.unlock_hook.ttl_secs must be between 60 and 3600",
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Switch {
    pub enabled: bool,
}

impl Default for Switch {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl Switch {
    pub fn enabled(&self) -> bool {
        self.enabled
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rule {
    enabled: Option<bool>,
    threshold: Option<u64>,
}

impl Rule {
    pub fn enabled(&self) -> bool {
        self.enabled_by_default(true)
    }

    pub fn enabled_by_default(&self, default: bool) -> bool {
        self.enabled.unwrap_or(default)
    }

    pub fn threshold(&self, default: u64) -> u64 {
        self.threshold.unwrap_or(default)
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiskRule {
    pub enabled: bool,
    pub threshold: u64,
    pub mounts: BTreeMap<String, Rule>,
}

impl Default for DiskRule {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold: 1024,
            mounts: BTreeMap::new(),
        }
    }
}

impl DiskRule {
    fn validate(&self) -> io::Result<()> {
        if self.threshold == 0 || self.mounts.values().any(|mount| mount.threshold == Some(0)) {
            return Err(io::Error::other("disk thresholds must be positive"));
        }
        if self.mounts.keys().any(|path| {
            path.len() >= 4096
                || !Path::new(path).is_absolute()
                || path.chars().any(char::is_control)
        }) {
            return Err(io::Error::other(
                "disk paths must be absolute, shorter than 4096 bytes, and contain no control characters",
            ));
        }
        Ok(())
    }
}
