use std::time::Duration;

use super::{sample, Observation};
use crate::config::Config;
use crate::delta::Severity;
use crate::probes::sample_id;

const KIND: &str = "stale_heartbeat";

pub fn threshold(config: &Config) -> Option<Duration> {
    let rule = &config.rules.stale_heartbeat;
    rule.enabled()
        .then(|| Duration::from_secs(rule.threshold(3 * u64::from(config.poll_interval_secs))))
}

pub fn observation(config: &Config, age: Duration, now: u64) -> Observation {
    let reading = threshold(config).filter(|&limit| age >= limit).map(|_| {
        sample(
            "host",
            Severity::Warning,
            age.as_secs(),
            sample_id(KIND, now, "host"),
        )
    });
    Observation::host(KIND, "host", reading)
}
