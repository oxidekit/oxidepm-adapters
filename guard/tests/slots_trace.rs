use std::fmt::Write;
use std::io;
use std::time::{Duration, Instant};

use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::floors::{Evaluator, Snapshot};
use oxidepm_adapter_guard::sample::{MetricValue, Reading, RAM_METRIC, SWAP_METRIC};
use oxidepm_adapter_guard::state::State;
use oxidepm_adapter_guard::{Clock, Sample, Sampler};
use serde_json::{json, Value};

const TRACE_CONFIG: &str = r#"
minimum_dwell_seconds = 4
release_spacing_seconds = 5

[floors.thresholds.load_1m]
warn_enter = 8
warn_exit = 6
freeze_enter = 10
freeze_exit = 9

[slot_rules.build]
min_slots = 1
max_slots = 5
throttle_slots = 3
freeze_slots = 1

[slot_rules.build.metrics.swap]
metric = "swap_used_bytes"
enter = 100
exit = 70
slots = 1
recover_after_seconds = 6

[slot_rules.agents]
min_slots = 0
max_slots = 3
throttle_slots = 2
"#;

struct Trace {
    start: Instant,
    evaluator: Evaluator,
}

struct At(Instant);

impl Clock for At {
    fn now(&self) -> Instant {
        self.0
    }
}

struct RecordedSample(Sample);

impl Sampler for RecordedSample {
    fn sample(&self) -> io::Result<Sample> {
        Ok(self.0.clone())
    }
}

impl Trace {
    fn new(config: &str, snapshot: Snapshot) -> Self {
        let start = Instant::now();
        let config = Config::parse(config).unwrap();
        let evaluator = Evaluator::new(&config, snapshot, &At(start)).unwrap();
        Self { start, evaluator }
    }

    fn sample(&mut self, second: u64, load: f64, swap: Option<u64>, ram: Option<u64>) -> Value {
        let mut sample =
            Sample::from([("load_1m".into(), Reading::Value(MetricValue::Scalar(load)))]);
        for (metric, bytes) in [(SWAP_METRIC, swap), (RAM_METRIC, ram)] {
            if let Some(bytes) = bytes {
                sample.insert(metric.into(), Reading::Value(MetricValue::Bytes(bytes)));
            }
        }
        self.evaluator.refresh(
            &At(self.start + Duration::from_secs(second)),
            &RecordedSample(sample),
        );
        self.status()
    }

    fn status(&self) -> Value {
        json!(self.evaluator.status())
    }
}

#[test]
fn replays_recorded_load_with_paced_recovery() {
    let config = r#"
        minimum_dwell_seconds = 2
        release_spacing_seconds = 3

        [slot_rules.build]
        min_slots = 1
        max_slots = 4

        [slot_rules.build.metrics.load]
        metric = "load_1m"
        enter = 12.5
        exit = 12.0
        slots = 1
    "#;
    let mut trace = Trace::new(config, Snapshot::default());
    let mut timeline = String::new();
    for line in include_str!("fixtures/slots_load.csv").lines().skip(1) {
        let (second, load) = line.split_once(',').unwrap();
        let status = trace.sample(second.parse().unwrap(), load.parse().unwrap(), None, None);
        writeln!(timeline, "{second}: {}", status["slots"]["build"]).unwrap();
    }
    assert_eq!(timeline, include_str!("fixtures/slots_load_timeline.txt"));
}

#[test]
fn replays_the_slot_timeline_and_records_each_change() {
    let mut trace = Trace::new(TRACE_CONFIG, Snapshot::default());
    let mut timeline = String::new();
    let mut recorded = 0;
    for line in include_str!("fixtures/slots_trace.csv").lines().skip(1) {
        let fields: Vec<_> = line.split(',').collect();
        let second = fields[0].parse().unwrap();
        let load = fields[1].parse().unwrap();
        let swap = fields[2].parse().ok();
        let status = trace.sample(second, load, swap, None);
        let build = status["slots"]["build"].as_u64().unwrap();
        let agents = status["slots"]["agents"].as_u64().unwrap();
        assert!((1..=5).contains(&build));
        assert!((0..=3).contains(&agents));
        writeln!(timeline, "{second}: build={build} agents={agents}").unwrap();

        let reasons = status["slot_reasons"].as_array().unwrap();
        for change in &reasons[recorded..] {
            writeln!(
                timeline,
                "  {} {} -> {}: {}",
                change["pool"].as_str().unwrap(),
                change["from"],
                change["to"],
                change["reason"].as_str().unwrap()
            )
            .unwrap();
        }
        recorded = reasons.len();
    }
    assert_eq!(timeline, include_str!("fixtures/slots_timeline.txt"));
}

#[test]
fn lower_ram_and_higher_swap_apply_the_strictest_limit() {
    let config = format!(
        r#"{TRACE_CONFIG}
        [slot_rules.build.metrics.ram]
        metric = "ram_available_bytes"
        enter = 200
        exit = 300
        slots = 2
        "#
    );
    let mut trace = Trace::new(&config, Snapshot::default());
    for (second, swap, ram, slots) in [
        (0, 100, 200, 5),
        (1, 100, 199, 2),
        (2, 101, 199, 1),
        (3, 70, 200, 1),
        (9, 70, 200, 2),
        (10, 70, 300, 2),
        (14, 70, 300, 3),
    ] {
        let status = trace.sample(second, 2.0, Some(swap), Some(ram));
        assert_eq!(status["slots"]["build"], slots, "at {second}");
    }
    assert_eq!(
        trace.status()["slot_reasons"][3]["reason"],
        "ram_available_bytes=300 (rule ram)"
    );
}

#[test]
fn restores_slot_limits_and_history_with_a_fresh_recovery_timer() {
    let mut trace = Trace::new(TRACE_CONFIG, Snapshot::default());
    trace.sample(0, 2.0, Some(101), None);
    let prior = trace.sample(5, 2.0, Some(70), None);

    let dir = tempfile::tempdir().unwrap();
    let mut state = State::open(dir.path()).unwrap();
    state.save(dir.path(), trace.evaluator.snapshot()).unwrap();
    let snapshot = State::open(dir.path()).unwrap().snapshot();

    let mut restarted = Trace::new(TRACE_CONFIG, snapshot.clone());
    assert_eq!(restarted.status()["slots"], prior["slots"]);
    assert_eq!(restarted.status()["slot_reasons"], prior["slot_reasons"]);
    for second in [0, 5] {
        assert_eq!(
            restarted.sample(second, 2.0, Some(70), None)["slots"]["build"],
            1
        );
    }
    assert_eq!(
        restarted.sample(6, 2.0, Some(70), None)["slots"]["build"],
        2
    );

    let higher_floor = TRACE_CONFIG
        .replace("min_slots = 1", "min_slots = 2")
        .replace("freeze_slots = 1", "freeze_slots = 2")
        .replace("\nslots = 1", "\nslots = 2");
    let reconfigured = Trace::new(&higher_floor, snapshot).status();
    assert_eq!(reconfigured["slots"]["build"], 2);
    assert_eq!(
        reconfigured["slot_reasons"][1],
        json!({"pool": "build", "from": 1, "to": 2, "reason": "slot_bounds=2..=5 (rule min_slots)"})
    );
}

#[test]
fn keeps_only_the_latest_slot_changes_on_disk() {
    let config = TRACE_CONFIG
        .replace("release_spacing_seconds = 5", "release_spacing_seconds = 1")
        .replace("recover_after_seconds = 6", "recover_after_seconds = 1")
        .replace("max_slots = 5", "max_slots = 2")
        .replace("throttle_slots = 3", "throttle_slots = 2");
    let mut trace = Trace::new(&config, Snapshot::default());
    for cycle in 0..40 {
        let second = cycle * 3;
        trace.sample(second, 2.0, Some(101 + cycle), None);
        trace.sample(second + 1, 2.0, Some(70), None);
        trace.sample(second + 2, 2.0, Some(70), None);
    }
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::open(dir.path()).unwrap();
    state.save(dir.path(), trace.evaluator.snapshot()).unwrap();
    let snapshot = State::open(dir.path()).unwrap().snapshot();
    let status = Trace::new(&config, snapshot).status();
    let reasons = status["slot_reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 64);
    assert_eq!(reasons[0]["reason"], "swap_used_bytes=109 (rule swap)");
    assert_eq!(reasons[63]["reason"], "swap_used_bytes=70 (rule swap)");
}

#[test]
fn refuses_invalid_metric_slot_rules_by_name() {
    for (field, value) in [
        ("metric = \"swap_used_bytes\"", "metric = \"missing\""),
        (
            "metric = \"swap_used_bytes\"",
            "metric = \"disk_free_bytes.unknown\"",
        ),
        ("enter = 100", "enter = 100.5"),
        ("exit = 70", "exit = 100"),
        ("\nslots = 1", "\nslots = 0"),
        ("\nslots = 1", "\nslots = 6"),
        ("recover_after_seconds = 6", "recover_after_seconds = 0"),
        ("metrics.swap]", "metrics.\"bad name\"]"),
    ] {
        let invalid = TRACE_CONFIG.replace(field, value);
        let error = Config::parse(&invalid).unwrap_err().to_string();
        assert!(error.starts_with("E_GUARD_CONFIG_SLOT_RULE: "), "{error}");
        assert!(error.contains("slot_rules.build.metrics."), "{error}");
    }
}
