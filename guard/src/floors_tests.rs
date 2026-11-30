use std::cell::Cell;
use std::io;
use std::time::{Duration, Instant};

use super::*;
use crate::sample::{MetricValue, Reading, LOAD_METRICS};
use crate::Sample;

const LOAD: &str = LOAD_METRICS[0];

struct FakeClock(Cell<Instant>);

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.0.get()
    }
}

struct FakeSampler(Option<Sample>);

impl Sampler for FakeSampler {
    fn sample(&self) -> io::Result<Sample> {
        self.0
            .clone()
            .ok_or_else(|| io::Error::other("sample missed"))
    }
}

struct Trace {
    start: Instant,
    clock: FakeClock,
    evaluator: Evaluator,
}

impl Trace {
    fn new() -> Self {
        let config = trace_config();
        let start = Instant::now();
        let clock = FakeClock(Cell::new(start));
        let evaluator = Evaluator::new(&config, Snapshot::default(), &clock).unwrap();
        Self {
            start,
            clock,
            evaluator,
        }
    }

    fn update(&mut self, seconds: u64, sample: Option<Sample>) -> Status {
        self.clock.0.set(self.start + Duration::from_secs(seconds));
        self.evaluator.refresh(&self.clock, &FakeSampler(sample));
        self.evaluator.status()
    }

    fn load(&mut self, seconds: u64, load: f64) -> Status {
        self.update(
            seconds,
            Some(Sample::from([(LOAD.to_owned(), load_reading(load))])),
        )
    }
}

fn trace_config() -> Config {
    Config::parse(
        r#"
        minimum_dwell_seconds = 4
        release_spacing_seconds = 8

        [floors.thresholds.load_1m]
        warn_enter = 8.0
        warn_exit = 6.0
        freeze_enter = 10.0
        freeze_exit = 9.0
        "#,
    )
    .unwrap()
}

fn load_reading(load: f64) -> Reading {
    Reading::Value(MetricValue::Scalar(load))
}

#[test]
fn oscillating_samples_respect_dwell_and_exit_thresholds() {
    let mut trace = Trace::new();
    for (second, load, level, combined) in [
        (0, 8.0, Level::Ok, GuardLevel::Ok),
        (1, 8.1, Level::Warn, GuardLevel::Throttle),
        (2, 5.9, Level::Warn, GuardLevel::Throttle),
        (3, 8.1, Level::Warn, GuardLevel::Throttle),
        (4, 5.9, Level::Warn, GuardLevel::Throttle),
        (5, 7.9, Level::Warn, GuardLevel::Throttle),
        (6, 6.0, Level::Ok, GuardLevel::Throttle),
        (7, 8.1, Level::Ok, GuardLevel::Throttle),
        (9, 6.0, Level::Ok, GuardLevel::Ok),
    ] {
        let status = trace.load(second, load);
        assert_eq!(status.metrics[LOAD].level, level, "at {second}");
        assert_eq!(status.state, combined, "at {second}");
    }
}

#[test]
fn combined_release_is_spaced_one_level_at_a_time() {
    let mut trace = Trace::new();
    for (second, load, level, combined) in [
        (0, 11.0, Level::Warn, GuardLevel::Throttle),
        (3, 11.0, Level::Warn, GuardLevel::Throttle),
        (4, 11.0, Level::Freeze, GuardLevel::Freeze),
        (8, 9.5, Level::Freeze, GuardLevel::Freeze),
        (9, 9.0, Level::Warn, GuardLevel::Freeze),
        (12, 5.0, Level::Warn, GuardLevel::Throttle),
        (13, 5.0, Level::Ok, GuardLevel::Throttle),
        (19, 5.0, Level::Ok, GuardLevel::Throttle),
        (20, 5.0, Level::Ok, GuardLevel::Ok),
    ] {
        let status = trace.load(second, load);
        assert_eq!(status.metrics[LOAD].level, level, "at {second}");
        assert_eq!(status.state, combined, "at {second}");
    }
}

#[test]
fn three_consecutive_misses_mark_only_the_unsampled_metric_stale() {
    let mut trace = Trace::new();
    let initial = trace.load(0, 9.0);
    let initial_load = &initial.metrics[LOAD];
    for (second, sample, stale) in [
        (8, None, false),
        (9, Some(Sample::new()), false),
        (
            10,
            Some(Sample::from([("load_5m".into(), load_reading(0.5))])),
            true,
        ),
    ] {
        let status = trace.update(second, sample);
        let metric = &status.metrics[LOAD];
        assert_eq!(status.state, GuardLevel::Throttle);
        assert_eq!(metric.value, initial_load.value);
        assert_eq!(metric.level, initial_load.level);
        assert_eq!(metric.sampler_stale, stale);
        if stale {
            assert_eq!(metric.availability, Availability::Unknown);
            assert!(metric.reason.starts_with("load_1m: unknown"), "{metric:?}");
            assert!(metric.reason.contains("last value 9"), "{metric:?}");
            assert_eq!(
                status.metrics["load_5m"].availability,
                Availability::Available
            );
            assert!(!status.metrics["load_5m"].sampler_stale);
        } else {
            assert_eq!(metric, initial_load);
        }
    }

    let recovered = trace.load(11, 6.0);
    let metric = &recovered.metrics[LOAD];
    assert!(!metric.sampler_stale);
    assert_eq!(metric.availability, Availability::Available);
    assert_eq!(metric.value, Some(MetricValue::Scalar(6.0)));
    assert_eq!(metric.level, Level::Ok);
    assert_eq!(recovered.state, GuardLevel::Ok);
}

#[test]
fn combines_upper_and_lower_floors_and_holds_on_a_partial_miss() {
    let config = Config::parse(
        r#"
        minimum_dwell_seconds = 1
        release_spacing_seconds = 1
        [floors]
        ram_available_min_bytes = 100
        swap_used_max_bytes = 100
        "#,
    )
    .unwrap();
    let start = Instant::now();
    let clock = FakeClock(Cell::new(start));
    let evaluator = Evaluator::new(&config, Snapshot::default(), &clock).unwrap();
    let mut trace = Trace {
        start,
        clock,
        evaluator,
    };

    for (second, ram, swap, ram_level, swap_level, combined) in [
        (
            0,
            110,
            Some(91),
            Level::Ok,
            Level::Warn,
            GuardLevel::Throttle,
        ),
        (
            1,
            99,
            Some(110),
            Level::Warn,
            Level::Freeze,
            GuardLevel::Freeze,
        ),
        (
            2,
            98,
            Some(79),
            Level::Freeze,
            Level::Warn,
            GuardLevel::Freeze,
        ),
        (3, 105, None, Level::Warn, Level::Warn, GuardLevel::Freeze),
        (4, 120, Some(80), Level::Ok, Level::Ok, GuardLevel::Throttle),
        (5, 120, Some(80), Level::Ok, Level::Ok, GuardLevel::Ok),
    ] {
        let mut sample =
            Sample::from([(RAM_METRIC.into(), Reading::Value(MetricValue::Bytes(ram)))]);
        if let Some(swap) = swap {
            sample.insert(SWAP_METRIC.into(), Reading::Value(MetricValue::Bytes(swap)));
        }
        let status = trace.update(second, Some(sample));
        assert_eq!(status.metrics[RAM_METRIC].level, ram_level, "at {second}");
        assert_eq!(status.metrics[SWAP_METRIC].level, swap_level, "at {second}");
        assert_eq!(status.state, combined, "at {second}");
    }
}

#[test]
fn unavailable_pressure_does_not_count_as_a_missed_sample() {
    const PRESSURE: &str = "psi_cpu_full_avg10";
    let mut trace = Trace::new();
    for second in 0..4 {
        let sample = Sample::from([(PRESSURE.into(), Reading::Unavailable)]);
        let status = trace.update(second, Some(sample));
        let metric = &status.metrics[PRESSURE];
        assert_eq!(metric.availability, Availability::Unavailable);
        assert!(!metric.sampler_stale);
        assert!(metric.reason.contains("unavailable"));
    }
}

#[test]
fn restores_stale_levels_and_restarts_transition_timers() {
    let mut trace = Trace::new();
    trace.load(0, 12.0);
    trace.load(4, 12.0);
    for second in 5..8 {
        trace.update(second, None);
    }
    let prior = trace.evaluator.status();
    assert_eq!(prior.state, GuardLevel::Freeze);
    assert!(prior.metrics[LOAD].sampler_stale);

    let temp = tempfile::tempdir().unwrap();
    let mut state = crate::state::State::open(temp.path()).unwrap();
    state.save(temp.path(), trace.evaluator.snapshot()).unwrap();
    let snapshot = crate::state::State::open(temp.path()).unwrap().snapshot();

    let mut restarted = Trace::new();
    restarted.evaluator = Evaluator::new(&trace_config(), snapshot, &restarted.clock).unwrap();
    assert_eq!(restarted.evaluator.status(), prior);
    let early = restarted.load(0, 5.0);
    assert_eq!(early.state, GuardLevel::Freeze);
    assert_eq!(early.metrics[LOAD].level, Level::Freeze);
    assert!(!early.metrics[LOAD].sampler_stale);
    let later = restarted.load(4, 5.0);
    assert_eq!(later.metrics[LOAD].level, Level::Warn);
    assert_eq!(later.state, GuardLevel::Freeze);
    assert_eq!(restarted.load(8, 5.0).state, GuardLevel::Throttle);
    assert_eq!(restarted.load(16, 5.0).state, GuardLevel::Ok);
}
