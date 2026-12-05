use std::io;

use oxidepm_adapter_runs::skeleton::valid_campaign;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub name: String,
    pub new_sha256: String,
    #[serde(default = "default_gate_secs")]
    pub gate_secs: u64,
    #[serde(default = "default_stable_secs")]
    pub stable_secs: u64,
    pub instances: Vec<Instance>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instance {
    pub app: String,
    pub target: String,
    pub artifact: String,
}

impl Spec {
    pub fn parse(input: &str) -> io::Result<Self> {
        let mut spec: Self =
            toml::from_str(input).map_err(|error: toml::de::Error| invalid(error.message()))?;
        if !valid_campaign(&spec.name) {
            return Err(invalid("invalid upgrade name"));
        }
        if spec.new_sha256.len() != 64 || !spec.new_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid("new_sha256 must be 64 hexadecimal digits"));
        }
        if !(5..=600).contains(&spec.gate_secs) {
            return Err(invalid("gate_secs must be between 5 and 600 seconds"));
        }
        if !(1..=120).contains(&spec.stable_secs) {
            return Err(invalid("stable_secs must be between 1 and 120 seconds"));
        }
        if !(1..=32).contains(&spec.instances.len()) {
            return Err(invalid("there must be between 1 and 32 instances"));
        }
        spec.new_sha256.make_ascii_lowercase();
        Ok(spec)
    }
}

fn default_gate_secs() -> u64 {
    60
}

fn default_stable_secs() -> u64 {
    10
}

pub(crate) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
