//! Least-squares trend fits over the most recent time window.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::time::Duration;

use serde::Serialize;

use super::source::Sample;
use super::Watch;

const HOUR_MS: f64 = 3_600_000.0;
const MIB: f64 = 1024.0 * 1024.0;
const MIN_POINTS: usize = 20;
const MIN_T: f64 = 4.0;

#[derive(Clone, Copy, Debug, Serialize)]
pub(super) struct Fit {
    pub(super) slope_per_hour: f64,
    stderr: f64,
    pub(super) t: f64,
    n: usize,
}

fn fit(points: impl Iterator<Item = (u64, f64)>, window: RangeInclusive<u64>) -> Option<Fit> {
    let points: Vec<_> = points
        .filter(|(time, _)| window.contains(time))
        .map(|(time, value)| ((time - window.start()) as f64 / HOUR_MS, value))
        .collect();
    let n = points.len();
    if n < MIN_POINTS {
        return None;
    }
    let x_mean = points.iter().map(|(x, _)| x).sum::<f64>() / n as f64;
    let y_mean = points.iter().map(|(_, y)| y).sum::<f64>() / n as f64;
    let xx: f64 = points.iter().map(|(x, _)| (x - x_mean).powi(2)).sum();
    if xx == 0.0 {
        return None;
    }
    let xy: f64 = points
        .iter()
        .map(|(x, y)| (x - x_mean) * (y - y_mean))
        .sum();
    let slope = xy / xx;
    let rss: f64 = points
        .iter()
        .map(|(x, y)| (y - y_mean - slope * (x - x_mean)).powi(2))
        .sum();
    let stderr = (rss / (n - 2) as f64 / xx).sqrt();
    let t = if slope == 0.0 {
        0.0
    } else {
        (slope / stderr).clamp(-f64::MAX, f64::MAX)
    };
    Some(Fit {
        slope_per_hour: slope,
        stderr,
        t,
        n,
    })
}

#[derive(Clone, Copy)]
pub(super) struct AlarmValue {
    pub(super) code: &'static str,
    pub(super) value: f64,
    pub(super) threshold: f64,
}

#[derive(Default)]
pub(super) struct Evaluation {
    pub(super) fits: BTreeMap<&'static str, Fit>,
    pub(super) alarms: Vec<AlarmValue>,
}

impl Evaluation {
    pub(super) fn new<'a>(
        watch: &Watch<'_>,
        samples: impl Iterator<Item = &'a Sample> + Clone,
        last: &Sample,
    ) -> Self {
        let mut result = Self::default();
        let window = window_ending(watch.window, last.t_ms);
        for metric in [
            Metric {
                key: "rss",
                trend: "trend.rss",
                max: "max.rss",
                scale: MIB,
                value: |s| s.rss_bytes,
                threshold: watch.rss_per_hour,
                limit: watch.max_rss,
            },
            Metric {
                key: "disk",
                trend: "trend.disk",
                max: "max.disk",
                scale: MIB,
                value: |s| s.disk_bytes,
                threshold: watch.disk_per_hour,
                limit: watch.max_disk,
            },
            Metric {
                key: "probe",
                trend: "trend.probe",
                max: "max.probe",
                scale: 1.0,
                value: |s| s.probe_ms,
                threshold: watch.probe_per_hour,
                limit: None,
            },
        ] {
            let points = samples
                .clone()
                .filter_map(|sample| metric.measure(sample).map(|value| (sample.t_ms, value)));
            if let Some(fit) = fit(points, window.clone()) {
                if fit.slope_per_hour >= metric.threshold && fit.t >= MIN_T {
                    result.alarms.push(AlarmValue {
                        code: metric.trend,
                        value: fit.slope_per_hour,
                        threshold: metric.threshold,
                    });
                }
                result.fits.insert(metric.key, fit);
            }
            if let (Some(limit), Some(value)) = (metric.limit, metric.measure(last)) {
                if value >= limit {
                    result.alarms.push(AlarmValue {
                        code: metric.max,
                        value,
                        threshold: limit,
                    });
                }
            }
        }
        result
    }
}

fn window_ending(window: Duration, now: u64) -> RangeInclusive<u64> {
    now.saturating_sub(window.as_millis() as u64)..=now
}

struct Metric {
    key: &'static str,
    trend: &'static str,
    max: &'static str,
    scale: f64,
    value: fn(&Sample) -> Option<u64>,
    threshold: f64,
    limit: Option<f64>,
}

impl Metric {
    fn measure(&self, sample: &Sample) -> Option<f64> {
        (self.value)(sample).map(|bytes| bytes as f64 / self.scale)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::soak::source::Source;

    struct Synthetic {
        minute: u64,
        seed: u64,
        profile: fn(u64) -> u64,
    }

    impl Source for Synthetic {
        fn sample(&mut self) -> std::io::Result<Sample> {
            let drift = (self.profile)(self.minute);
            self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let noise = (self.seed >> 40) % (MIB as u64 / 10);
            let sample = Sample {
                t_ms: self.minute * 60_000,
                rss_bytes: Some(64 * MIB as u64 + drift + noise),
                ..Sample::default()
            };
            self.minute += 1;
            Ok(sample)
        }
    }

    fn watch() -> Watch<'static> {
        Watch {
            app: "fixture",
            disk_dir: None,
            probe: &[],
            slice: Duration::from_secs(3),
            interval: Duration::from_secs(1),
            probe_timeout: Duration::from_secs(1),
            window: Duration::from_secs(3_600),
            rss_per_hour: 10.0,
            disk_per_hour: 50.0,
            probe_per_hour: 50.0,
            max_rss: None,
            max_disk: None,
        }
    }

    fn observe(samples: &VecDeque<Sample>) -> Evaluation {
        Evaluation::new(&watch(), samples.iter(), samples.back().unwrap())
    }

    #[test]
    fn a_slow_rss_leak_raises_a_trend_within_the_window() {
        let mut clock = Synthetic {
            minute: 0,
            seed: 42,
            profile: |minute| minute * MIB as u64,
        };
        let mut samples = VecDeque::new();
        for _ in 0..60 {
            samples.push_back(clock.sample().unwrap());
            let eval = observe(&samples);
            if eval.alarms.iter().any(|alarm| alarm.code == "trend.rss") {
                let fit = eval.fits["rss"];
                assert!((59.0..61.0).contains(&fit.slope_per_hour));
                assert!(fit.t >= 4.0);
                return;
            }
        }
        panic!("leak did not raise a trend within one hour");
    }

    #[test]
    fn flat_noise_does_not_raise_a_trend_over_six_hours() {
        let mut clock = Synthetic {
            minute: 0,
            seed: 42,
            profile: |_| 0,
        };
        let mut samples = VecDeque::new();
        for _ in 0..360 {
            samples.push_back(clock.sample().unwrap());
            assert!(observe(&samples).alarms.is_empty());
        }
    }

    #[test]
    fn the_fit_ages_out_a_step_change() {
        let mut clock = Synthetic {
            minute: 0,
            seed: 42,
            profile: |minute| if minute >= 30 { 100 * MIB as u64 } else { 0 },
        };
        let samples = (0..120)
            .map(|_| clock.sample().unwrap())
            .collect::<VecDeque<_>>();
        let eval = observe(&samples);
        assert!(eval.alarms.is_empty());
        assert!(eval.fits["rss"].slope_per_hour.abs() < 0.1);
    }

    #[test]
    fn nineteen_measurements_give_no_verdict() {
        let mut clock = Synthetic {
            minute: 0,
            seed: 42,
            profile: |minute| minute * MIB as u64,
        };
        let samples = (0..19)
            .map(|_| clock.sample().unwrap())
            .collect::<VecDeque<_>>();
        let eval = observe(&samples);
        assert!(eval.fits.is_empty());
        assert!(eval.alarms.is_empty());
    }
}
