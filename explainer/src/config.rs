//! The explainer's settings file, `<state>/config.toml`.

use std::fmt;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use rustix::fs::OFlags;
use serde::Deserialize;

use crate::endpoint::{Endpoint, EndpointError};

pub const MAX_CONFIG_BYTES: u64 = 16 * 1024;
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8091/v1/chat/completions";

#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    NotRegular,
    TooLarge,
    Parse(String),
    Invalid(String),
    Endpoint(EndpointError),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "explainer settings: {err}"),
            Self::NotRegular => f.write_str("explainer settings file is not a regular file"),
            Self::TooLarge => f.write_str("explainer settings file is over 16 KiB"),
            Self::Parse(why) => write!(f, "explainer settings: {why}"),
            Self::Invalid(why) => write!(f, "explainer settings: {why}"),
            Self::Endpoint(err) => write!(f, "explainer settings: {err}"),
        }
    }
}

impl std::error::Error for ConfigError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum Kind {
    #[serde(rename = "chat-completions")]
    ChatCompletions,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Provider {
    pub enabled: bool,
    pub kind: Kind,
    pub endpoint: String,
    pub model: String,
    pub timeout_secs: u64,
    pub max_output_tokens: u32,
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            enabled: false,
            kind: Kind::ChatCompletions,
            endpoint: DEFAULT_ENDPOINT.to_owned(),
            model: "local".to_owned(),
            timeout_secs: 30,
            max_output_tokens: 400,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Budget {
    pub daily_calls: u32,
    pub daily_tokens: u64,
    pub per_item_cooldown_secs: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            daily_calls: 20,
            daily_tokens: 100_000,
            per_item_cooldown_secs: 600,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub provider: Provider,
    pub budget: Budget,
}

fn model_ok(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

impl Config {
    /// Read `<state>/config.toml`. A missing file gives the defaults.
    pub fn load(state: &Path) -> Result<Self, ConfigError> {
        let path = state.join("config.toml");
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) if err.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
                return Err(ConfigError::NotRegular)
            }
            Err(err) => return Err(ConfigError::Io(err)),
        };
        let meta = file.metadata().map_err(ConfigError::Io)?;
        if !meta.is_file() {
            return Err(ConfigError::NotRegular);
        }
        if meta.len() > MAX_CONFIG_BYTES {
            return Err(ConfigError::TooLarge);
        }
        let mut text = String::new();
        file.take(MAX_CONFIG_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|_| ConfigError::Parse("the file is not valid text".to_owned()))?;
        if text.len() as u64 > MAX_CONFIG_BYTES {
            return Err(ConfigError::TooLarge);
        }
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let config: Config =
            toml::from_str(text).map_err(|err| ConfigError::Parse(err.message().to_owned()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let p = &self.provider;
        if !model_ok(&p.model) {
            return Err(ConfigError::Invalid(
                "model is not a plain token".to_owned(),
            ));
        }
        if !(1..=120).contains(&p.timeout_secs) {
            return Err(ConfigError::Invalid(
                "timeout_secs must be 1 to 120".to_owned(),
            ));
        }
        if !(16..=1000).contains(&p.max_output_tokens) {
            return Err(ConfigError::Invalid(
                "max_output_tokens must be 16 to 1000".to_owned(),
            ));
        }
        let b = &self.budget;
        if b.daily_calls > 1000 {
            return Err(ConfigError::Invalid(
                "daily_calls is at most 1000".to_owned(),
            ));
        }
        if b.daily_tokens > 10_000_000 {
            return Err(ConfigError::Invalid(
                "daily_tokens is at most 10000000".to_owned(),
            ));
        }
        if b.per_item_cooldown_secs > 86_400 {
            return Err(ConfigError::Invalid(
                "per_item_cooldown_secs is at most 86400".to_owned(),
            ));
        }
        // The endpoint is checked even while the provider is off, so a bad file is caught early.
        self.endpoint().map(|_| ())
    }

    pub fn endpoint(&self) -> Result<Endpoint, ConfigError> {
        Endpoint::parse(&self.provider.endpoint).map_err(ConfigError::Endpoint)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.provider.timeout_secs)
    }
}
