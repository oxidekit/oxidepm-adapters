//! Host load and memory samples supplied by a source outside the timing logic.

use serde::{Deserialize, Serialize};

/// A host observation. A missing field means the source could not measure it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    /// One-minute load average.
    pub load: Option<f64>,
    /// Available memory in KiB.
    pub mem_avail_kib: Option<u64>,
    /// Free swap in KiB.
    pub swap_free_kib: Option<u64>,
    /// CPU pressure stall percentage, `some avg10`.
    pub cpu_psi: Option<f64>,
}

/// Supplies observations at both ends of a timed run.
pub trait LoadSource {
    fn sample(&mut self) -> Sample;

    fn unavailable_reason(&self) -> &'static str {
        "the host metrics source supplied no observations"
    }
}

/// The default inside the sandbox. A daemon snapshot source can implement
/// [`LoadSource`] when it provides host metrics.
#[derive(Debug, Default)]
pub struct SandboxLoad;

impl SandboxLoad {
    const fn observation() -> Sample {
        Sample {
            load: None,
            mem_avail_kib: None,
            swap_free_kib: None,
            cpu_psi: None,
        }
    }
}

impl LoadSource for SandboxLoad {
    fn sample(&mut self) -> Sample {
        Self::observation()
    }

    fn unavailable_reason(&self) -> &'static str {
        "sandboxed adapters cannot read host load"
    }
}

pub(super) fn nonnegative(value: f64) -> Option<f64> {
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn number(value: &str) -> Option<f64> {
    nonnegative(value.parse().ok()?)
}

/// Parse the one-minute value from load average text.
pub fn parse_loadavg(text: &str) -> Option<f64> {
    number(text.split_ascii_whitespace().next()?)
}

/// Parse `MemAvailable` and `SwapFree` from memory information in KiB.
pub fn parse_meminfo(text: &str) -> (Option<u64>, Option<u64>) {
    let mut available = None;
    let mut swap = None;
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let target = match fields.next() {
            Some("MemAvailable:") => &mut available,
            Some("SwapFree:") => &mut swap,
            _ => continue,
        };
        let value = fields.next().and_then(|s| s.parse().ok());
        if fields.next() == Some("kB") {
            *target = value;
        }
    }
    (available, swap)
}

/// Parse `some avg10` from CPU pressure text.
pub fn parse_cpu_pressure(text: &str) -> Option<f64> {
    text.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        if fields.next()? != "some" {
            return None;
        }
        fields.find_map(|field| number(field.strip_prefix("avg10=")?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canned_host_metrics() {
        assert_eq!(parse_loadavg("0.57 0.45 0.37 1/497 925\n"), Some(0.57));
        assert_eq!(parse_loadavg("NaN 0.45 0.37"), None);
        assert_eq!(
            parse_meminfo("MemTotal: 16384 kB\nMemAvailable: 8192 kB\nSwapFree: 0 kB\n"),
            (Some(8192), Some(0))
        );
        assert_eq!(parse_meminfo("MemAvailable: 7 GB\n"), (None, None));
        assert_eq!(
            parse_cpu_pressure("some avg10=2.15 avg60=0.1 total=5\nfull avg10=9.00\n"),
            Some(2.15)
        );
        assert_eq!(parse_cpu_pressure("full avg10=9.00"), None);
    }

    #[test]
    fn sandbox_source_returns_no_host_data_without_accessing_proc() {
        // The very same observation can be made at compile time, with no filesystem.
        const OBSERVATION: Sample = SandboxLoad::observation();
        assert_eq!(OBSERVATION, Sample::default());
        assert_eq!(SandboxLoad.sample(), OBSERVATION);
        assert_eq!(
            SandboxLoad.unavailable_reason(),
            "sandboxed adapters cannot read host load"
        );
    }
}
