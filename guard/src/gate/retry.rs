use chrono::TimeDelta;

use crate::config::RetryConfig;

use super::{random_u32, GateError};

#[derive(Debug, PartialEq, Eq)]
pub enum RetryRelease {
    Queued { id: String },
    Capped,
}

pub(super) fn backoff(config: RetryConfig, attempt: u32) -> Result<TimeDelta, GateError> {
    let sample = if config.jitter_percent == 0 {
        0
    } else {
        random_u32()?
    };
    Ok(delay(config, attempt, sample))
}

fn delay(config: RetryConfig, attempt: u32, sample: u32) -> TimeDelta {
    let base_seconds =
        (config.backoff_seconds * (1_i64 << (attempt - 1))).min(config.backoff_max_seconds);
    let base_ms = base_seconds * 1000;
    let spread = base_ms * config.jitter_percent / 100;
    let offset = i128::from(2 * spread) * i128::from(sample) / i128::from(u32::MAX);
    TimeDelta::milliseconds(base_ms - spread + offset as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_backoff_up_to_its_cap() {
        let config = RetryConfig {
            jitter_percent: 0,
            ..RetryConfig::default()
        };
        for (attempt, seconds) in (1..).zip([30, 60, 120, 240, 300, 300]) {
            assert_eq!(delay(config, attempt, 0), TimeDelta::seconds(seconds));
        }
    }

    #[test]
    fn jitter_stays_within_the_configured_percentage() {
        let config = RetryConfig::default();
        assert_eq!(delay(config, 1, 0), TimeDelta::seconds(24));
        assert_eq!(delay(config, 1, u32::MAX), TimeDelta::seconds(36));
        assert_eq!(delay(config, 5, 0), TimeDelta::seconds(240));
        assert_eq!(delay(config, 5, u32::MAX), TimeDelta::seconds(360));
        let middle = delay(config, 5, u32::MAX / 2);
        assert!((TimeDelta::milliseconds(299_999)..=TimeDelta::seconds(300)).contains(&middle));
    }
}
