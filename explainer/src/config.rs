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
use crate::remote::{RemoteEndpoint, RemoteEndpointError};

pub const MAX_CONFIG_BYTES: u64 = 16 * 1024;
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8091/v1/chat/completions";
/// The monthly spending cap for remote calls when none is set: 5 USD.
pub const DEFAULT_MONTHLY_MICRO_USD: u64 = 5_000_000;
/// The highest monthly spending cap that may be set: 50 USD.
pub const MAX_MONTHLY_MICRO_USD: u64 = 50_000_000;
/// The most output tokens one loopback request may ask for.
const MAX_LOCAL_OUTPUT_TOKENS: u32 = 1000;
/// The same for the remote kind. It is higher because the model's thinking counts too.
const MAX_REMOTE_OUTPUT_TOKENS: u32 = 4000;
/// The highest price per million tokens that may be set: 1000 USD.
pub const MAX_PRICE_MICRO_USD_PER_MTOK: u64 = 1_000_000_000;

#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    NotRegular,
    TooLarge,
    Parse(String),
    Invalid(String),
    Endpoint(EndpointError),
    RemoteEndpoint(RemoteEndpointError),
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
            Self::RemoteEndpoint(err) => write!(f, "explainer settings: {err}"),
        }
    }
}

impl std::error::Error for ConfigError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum Kind {
    /// A chat completions server on this machine.
    #[serde(rename = "chat-completions")]
    ChatCompletions,
    /// Anthropic's Messages API on a host from the manifest list. Calls cost money.
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
}

/// How much work the remote model puts into a reply, thinking included.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    #[default]
    Low,
    Medium,
    High,
}

impl Effort {
    /// The name used in the settings file and in the request.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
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
    /// For the remote kind: the endpoint's host name, typed out as consent to send bundles there.
    pub confirm_remote: String,
    /// For the remote kind: the price of input tokens, in millionths of a US dollar per million.
    pub price_in_micro_usd_per_mtok: u64,
    /// For the remote kind: the price of output tokens, in millionths of a US dollar per million.
    pub price_out_micro_usd_per_mtok: u64,
    /// For the remote kind: sent with every request. The loopback kind does not use it.
    pub effort: Effort,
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
            confirm_remote: String::new(),
            price_in_micro_usd_per_mtok: 0,
            price_out_micro_usd_per_mtok: 0,
            effort: Effort::Low,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Budget {
    pub daily_calls: u32,
    pub daily_tokens: u64,
    pub per_item_cooldown_secs: u64,
    /// Most money remote calls may cost in one UTC calendar month, in millionths of a US
    /// dollar. Zero refuses every remote call.
    pub monthly_micro_usd: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            daily_calls: 20,
            daily_tokens: 100_000,
            per_item_cooldown_secs: 600,
            monthly_micro_usd: DEFAULT_MONTHLY_MICRO_USD,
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
        let most = match p.kind {
            Kind::ChatCompletions => MAX_LOCAL_OUTPUT_TOKENS,
            Kind::AnthropicMessages => MAX_REMOTE_OUTPUT_TOKENS,
        };
        if !(16..=most).contains(&p.max_output_tokens) {
            return Err(ConfigError::Invalid(format!(
                "max_output_tokens must be 16 to {most}"
            )));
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
        if b.monthly_micro_usd > MAX_MONTHLY_MICRO_USD {
            return Err(ConfigError::Invalid(format!(
                "monthly_micro_usd is at most {MAX_MONTHLY_MICRO_USD}"
            )));
        }
        // The endpoint is checked even while the provider is off, so a bad file is caught early.
        match p.kind {
            Kind::ChatCompletions => self.endpoint().map(|_| ()),
            Kind::AnthropicMessages => self.validate_remote(),
        }
    }

    fn validate_remote(&self) -> Result<(), ConfigError> {
        let p = &self.provider;
        let endpoint = self.remote_endpoint()?;
        // The remote model has no default: the loopback default name means none was set.
        if p.model == Provider::default().model {
            return Err(ConfigError::Invalid(
                "model must be set for the anthropic-messages kind".to_owned(),
            ));
        }
        if p.confirm_remote != endpoint.host() {
            return Err(ConfigError::Invalid(format!(
                "confirm_remote must be the exact host name \"{}\" to allow sending bundles to it",
                endpoint.host()
            )));
        }
        for (name, price) in [
            ("price_in_micro_usd_per_mtok", p.price_in_micro_usd_per_mtok),
            (
                "price_out_micro_usd_per_mtok",
                p.price_out_micro_usd_per_mtok,
            ),
        ] {
            if !(1..=MAX_PRICE_MICRO_USD_PER_MTOK).contains(&price) {
                return Err(ConfigError::Invalid(format!(
                    "{name} must be 1 to {MAX_PRICE_MICRO_USD_PER_MTOK} for the anthropic-messages kind"
                )));
            }
        }
        Ok(())
    }

    /// The loopback endpoint of the `chat-completions` kind.
    pub fn endpoint(&self) -> Result<Endpoint, ConfigError> {
        Endpoint::parse(&self.provider.endpoint).map_err(ConfigError::Endpoint)
    }

    /// The remote endpoint of the `anthropic-messages` kind.
    pub fn remote_endpoint(&self) -> Result<RemoteEndpoint, ConfigError> {
        RemoteEndpoint::parse(&self.provider.endpoint).map_err(ConfigError::RemoteEndpoint)
    }

    /// Where requests go, as `host:port`, for status lines and previews.
    pub fn destination(&self) -> Result<String, ConfigError> {
        Ok(match self.provider.kind {
            Kind::ChatCompletions => {
                let endpoint = self.endpoint()?;
                format!("{}:{}", endpoint.host_name(), endpoint.addrs()[0].port())
            }
            Kind::AnthropicMessages => format!("{}:443", self.remote_endpoint()?.host()),
        })
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.provider.timeout_secs)
    }
}
