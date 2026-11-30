use std::fs;
use std::io;
use std::path::Path;

use serde::Deserialize;

use crate::delta::Policy;

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub poll_interval_secs: u32,
    pub debounce_ms: u32,
    pub rate_limit_secs: u32,
    pub value_step: u64,
    pub rules: Rules,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            poll_interval_secs: 60,
            debounce_ms: 5_000,
            rate_limit_secs: 300,
            value_step: 1,
            rules: Rules::default(),
        }
    }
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
        for (name, rule) in [
            ("stuck", &config.rules.stuck),
            ("tree_cpu", &config.rules.tree_cpu),
            ("tree_ram", &config.rules.tree_ram),
            ("memory_limit_near", &config.rules.memory_limit_near),
        ] {
            if rule.threshold == Some(0) {
                return Err(io::Error::other(format!(
                    "rules.{name}.threshold must be positive"
                )));
            }
        }
        if config
            .rules
            .memory_limit_near
            .threshold
            .is_some_and(|value| value > 100)
        {
            return Err(io::Error::other(
                "rules.memory_limit_near.threshold must be at most 100",
            ));
        }
        Ok(config)
    }

    pub fn policy(&self) -> Policy {
        Policy {
            debounce_ms: u64::from(self.debounce_ms),
            rate_limit_ms: u64::from(self.rate_limit_secs) * 1_000,
            value_step: self.value_step,
        }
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
        self.enabled.unwrap_or(true)
    }

    pub fn threshold(&self, default: u64) -> u64 {
        self.threshold.unwrap_or(default)
    }
}
