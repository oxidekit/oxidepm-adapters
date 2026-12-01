use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Sampler;

pub const LOAD_METRICS: [&str; 3] = ["load_1m", "load_5m", "load_15m"];
pub const RAM_METRIC: &str = "ram_available_bytes";
pub const SWAP_METRIC: &str = "swap_used_bytes";
const DISK_METRIC_PREFIX: &str = "disk_free_bytes.";

pub const PRESSURE_METRICS: [(&str, [&str; 2]); 3] = [
    ("cpu", ["psi_cpu_some_avg10", "psi_cpu_full_avg10"]),
    ("memory", ["psi_memory_some_avg10", "psi_memory_full_avg10"]),
    ("io", ["psi_io_some_avg10", "psi_io_full_avg10"]),
];

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MetricValue {
    Bytes(u64),
    Scalar(f64),
}

impl fmt::Display for MetricValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bytes(value) => value.fmt(f),
            Self::Scalar(value) => value.fmt(f),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reading {
    Value(MetricValue),
    Unavailable,
}

/// A missing entry represents a read or parse failure for that metric.
pub type Sample = BTreeMap<String, Reading>;

pub fn disk_metric(mount: &str) -> String {
    format!("{DISK_METRIC_PREFIX}{mount}")
}

pub(crate) fn disk_mount(metric: &str) -> Option<&str> {
    metric.strip_prefix(DISK_METRIC_PREFIX)
}

pub struct ProcSampler {
    mounts: BTreeMap<String, PathBuf>,
}

impl ProcSampler {
    pub fn new(mounts: BTreeMap<String, PathBuf>) -> Self {
        Self { mounts }
    }

    pub fn disk_readings(&self) -> impl Iterator<Item = (&str, u64)> {
        self.mounts
            .iter()
            .filter_map(|(name, path)| Some((name.as_str(), disk_free_bytes(path)?)))
    }
}

impl Sampler for ProcSampler {
    fn sample(&self) -> io::Result<Sample> {
        let mut sample = Sample::new();
        if let Ok(text) = fs::read_to_string("/proc/loadavg") {
            add_readings(
                &mut sample,
                LOAD_METRICS,
                parse_loadavg(&text)
                    .map(|value| value.map(MetricValue::Scalar).map(Reading::Value)),
            );
        }
        if let Ok(text) = fs::read_to_string("/proc/meminfo") {
            add_readings(
                &mut sample,
                [RAM_METRIC, SWAP_METRIC],
                parse_meminfo(&text).map(|value| value.map(MetricValue::Bytes).map(Reading::Value)),
            );
        }
        for (file, names) in PRESSURE_METRICS {
            let readings = match fs::read_to_string(Path::new("/proc/pressure").join(file)) {
                Ok(text) => parse_pressure(&text),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    [Some(Reading::Unavailable); 2]
                }
                Err(_) => [None; 2],
            };
            add_readings(&mut sample, names, readings);
        }
        sample.extend(
            self.disk_readings().map(|(name, bytes)| {
                (disk_metric(name), Reading::Value(MetricValue::Bytes(bytes)))
            }),
        );
        Ok(sample)
    }
}

fn add_readings<const N: usize>(
    sample: &mut Sample,
    names: [&str; N],
    readings: [Option<Reading>; N],
) {
    for (name, reading) in names.into_iter().zip(readings) {
        if let Some(reading) = reading {
            sample.insert(name.to_owned(), reading);
        }
    }
}

fn parse_nonnegative(text: &str) -> Option<f64> {
    let value = text.parse::<f64>().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn parse_loadavg(text: &str) -> [Option<f64>; 3] {
    let mut fields = text.split_whitespace();
    std::array::from_fn(|_| fields.next().and_then(parse_nonnegative))
}

fn parse_meminfo(text: &str) -> [Option<u64>; 2] {
    let mut ram = None;
    let mut swap_total = None;
    let mut swap_free = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let dest = match fields.next() {
            Some("MemAvailable:") => &mut ram,
            Some("SwapTotal:") => &mut swap_total,
            Some("SwapFree:") => &mut swap_free,
            _ => continue,
        };
        *dest = fields
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|_| fields.next() == Some("kB"))
            .and_then(|value| value.checked_mul(1024));
    }
    [
        ram,
        swap_total
            .zip(swap_free)
            .and_then(|(total, free)| total.checked_sub(free)),
    ]
}

fn parse_pressure(text: &str) -> [Option<Reading>; 2] {
    let mut some = None;
    let mut full = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let dest = match fields.next() {
            Some("some") => &mut some,
            Some("full") => &mut full,
            _ => continue,
        };
        *dest = Some(
            fields
                .find_map(|field| field.strip_prefix("avg10="))
                .and_then(parse_nonnegative)
                .filter(|value| *value <= 100.0)
                .map(|value| Reading::Value(MetricValue::Scalar(value))),
        );
    }
    [
        some.flatten(),
        full.unwrap_or_else(|| some.is_some().then_some(Reading::Unavailable)),
    ]
}

fn disk_free_bytes(path: &Path) -> Option<u64> {
    let stats = rustix::fs::statfs(path).ok()?;
    stats.f_bavail.checked_mul(statfs_block_size(&stats)?)
}

pub(crate) fn statfs_block_size(stats: &rustix::fs::StatFs) -> Option<u64> {
    let block = if stats.f_frsize > 0 {
        stats.f_frsize
    } else {
        stats.f_bsize
    };
    u64::try_from(block).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_load_averages_independently() {
        for (text, expected) in [
            (
                "1.20 0.75 0.12 1/193 5678\n",
                [Some(1.2), Some(0.75), Some(0.12)],
            ),
            ("1.20 nan -1 1/193 5678\n", [Some(1.2), None, None]),
            ("", [None; 3]),
        ] {
            assert_eq!(parse_loadavg(text), expected, "{text:?}");
        }
    }

    #[test]
    fn parses_available_ram_and_used_swap_in_bytes() {
        for (text, expected) in [
            (
                "MemTotal: 8192 kB\nMemAvailable:  4096 kB\nSwapTotal: 2048 kB\nSwapFree: 1024 kB\n",
                [Some(4_194_304), Some(1_048_576)],
            ),
            ("SwapTotal: 0 kB\nSwapFree: 0 kB\n", [None, Some(0)]),
            (
                "MemAvailable: 5 kB\nSwapTotal: 1 kB\nSwapFree: 2 kB\n",
                [Some(5120), None],
            ),
            ("MemAvailable: 18446744073709551615 kB\n", [None; 2]),
        ] {
            assert_eq!(parse_meminfo(text), expected, "{text:?}");
        }
    }

    #[test]
    fn parses_pressure_with_or_without_full() {
        let some = "some avg10=0.25 avg60=0.13 avg300=0.05 total=34925\n";
        let full = "full avg10=0.15 avg60=0.03 avg300=0.01 total=125\n";
        let scalar = |value| Some(Reading::Value(MetricValue::Scalar(value)));
        assert_eq!(
            parse_pressure(&format!("{some}{full}")),
            [scalar(0.25), scalar(0.15)]
        );
        assert_eq!(
            parse_pressure(some),
            [scalar(0.25), Some(Reading::Unavailable)]
        );
        assert_eq!(
            parse_pressure(&format!("{some}full avg10=101.0 total=125\n")),
            [scalar(0.25), None]
        );
        assert_eq!(parse_pressure(""), [None; 2]);
    }
}
