use std::fs;
use std::io;
use std::path::Path;

use oxidepm_adapter_sentinel::delta::Policy;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub poll_interval_secs: u32,
    pub debounce_ms: u32,
    pub rate_limit_secs: u32,
    pub value_step: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            poll_interval_secs: 60,
            debounce_ms: 5_000,
            rate_limit_secs: 300,
            value_step: 1,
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
        let config: Self = toml::from_str(&text).map_err(io::Error::other)?;
        if config.poll_interval_secs == 0 || config.value_step == 0 {
            return Err(io::Error::other(
                "poll_interval_secs and value_step must be positive",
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
