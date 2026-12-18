use std::fs;
use std::os::unix::fs::PermissionsExt;

use oxidepm_adapter_guard::config::ForecastConfig;
use oxidepm_adapter_guard::ledger::forecast::{DiskFloors, Series};

const HOUR: i64 = 3600;
const GIB: u64 = 1 << 30;
const FLOORS: DiskFloors = DiskFloors {
    soft_bytes: 20 * GIB,
    hard_bytes: 10 * GIB,
};

#[test]
fn forecasts_both_floors_from_a_known_slope() {
    let mut series = Series::new(ForecastConfig::default());
    for index in 0..=288 {
        series.record_mount("scratch", index * 300, 76 * GIB - index as u64 * (GIB / 6));
    }
    let free = 28 * GIB;
    let forecast = series.forecast("scratch", 24 * HOUR, free, FLOORS, []);
    for (actual, expected) in [
        (forecast.hours_to_floor, 4.0),
        (forecast.hours_to_hard_floor, 9.0),
    ] {
        assert!(
            (actual.unwrap() - expected).abs() <= expected * 0.1,
            "expected {expected} h, got {actual:?}"
        );
    }
}

#[test]
fn a_delete_and_refill_does_not_make_the_forecast_imminent() {
    let mut series = Series::new(ForecastConfig::default());
    for index in 0..=288 {
        let spike = if (280..285).contains(&index) {
            500 * GIB
        } else {
            0
        };
        series.record_mount("scratch", index * 300, 40 * GIB + spike);
    }
    let forecast = series.forecast("scratch", 24 * HOUR, 40 * GIB, FLOORS, []);
    assert_eq!(forecast.hours_to_floor, None);
    assert_eq!(forecast.hours_to_hard_floor, None);
}

#[test]
fn flat_and_growing_free_space_have_no_forecast() {
    for growth in [0, GIB] {
        let mut series = Series::new(ForecastConfig::default());
        for hour in 0..=24 {
            series.record_mount("scratch", hour * HOUR, 30 * GIB + hour as u64 * growth);
        }
        let forecast = series.forecast("scratch", 24 * HOUR, 30 * GIB + 24 * growth, FLOORS, []);
        assert_eq!(forecast.hours_to_floor, None);
        assert_eq!(forecast.hours_to_hard_floor, None);
    }
}

#[test]
fn ranks_lanes_on_the_mount_by_bytes_gained() {
    let mut series = Series::new(ForecastConfig::default());
    for (lane, first_hour, gain) in [
        ("long", 20, 8),
        ("fast", 23, 5),
        ("shrinking", 23, -1),
        ("other-mount", 23, 100),
    ] {
        series.record_lane(lane, first_hour * HOUR, GIB);
        series.record_lane(lane, 24 * HOUR, (1 + gain) as u64 * GIB);
    }
    let forecast = series.forecast(
        "scratch",
        24 * HOUR,
        34 * GIB,
        FLOORS,
        ["fast", "long", "shrinking"],
    );
    let growers: Vec<_> = forecast
        .top_growers
        .iter()
        .map(|grower| (grower.lane.as_str(), grower.bytes_per_hour))
        .collect();
    assert_eq!(
        growers,
        [("long", (2 * GIB) as f64), ("fast", (5 * GIB) as f64)]
    );
    assert!(forecast.line.contains("long +2.0 GiB/h, fast +5.0 GiB/h"));
}

#[test]
fn series_saves_in_batches_and_flushes_on_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let config = ForecastConfig::default();
    let mut series = Series::new(config);
    let path = dir.path().join("series.json");
    for index in 0..10 {
        let now = index * 300;
        series.record_mount("scratch", now, 40 * GIB - index as u64);
        series.save_if_due(dir.path(), now).unwrap();
        assert_eq!(path.exists(), index == 9);
    }
    let written = fs::read(&path).unwrap();
    series.record_mount("scratch", HOUR, 28 * GIB);
    series.record_lane("build", 0, GIB);
    series.record_lane("build", HOUR, 3 * GIB);
    series.save_if_due(dir.path(), HOUR).unwrap();
    assert_eq!(fs::read(&path).unwrap(), written);
    series.flush(dir.path(), HOUR).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let before = series.forecast("scratch", HOUR, 28 * GIB, FLOORS, ["build"]);
    assert!(before.hours_to_floor.is_some());
    assert_eq!(before.top_growers.len(), 1);
    let loaded = Series::load(dir.path(), config, HOUR);
    assert_eq!(
        loaded.forecast("scratch", HOUR, 28 * GIB, FLOORS, ["build"]),
        before
    );

    fs::write(&path, b"{\n").unwrap();
    let damaged = Series::load(dir.path(), config, HOUR);
    let forecast = damaged.forecast("scratch", HOUR, 28 * GIB, FLOORS, ["build"]);
    assert_eq!(forecast.hours_to_floor, None);
    assert!(forecast.top_growers.is_empty());
}

#[test]
fn keeps_only_recent_samples_at_the_configured_cadence() {
    let dir = tempfile::tempdir().unwrap();
    let mut series = Series::new(ForecastConfig {
        interval_seconds: 600,
        window_hours: 24,
        retain_days: 1,
    });
    let now = 48 * HOUR;
    for second in (0..=now).step_by(300) {
        series.record_mount("scratch", second, 40 * GIB);
        series.record_lane("build", second, GIB);
    }
    series.flush(dir.path(), now).unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join("series.json")).unwrap()).unwrap();
    for (key, name, count) in [("mounts", "scratch", 145), ("lanes", "build", 289)] {
        let points = saved[key][name].as_array().unwrap();
        assert_eq!(points.len(), count);
        assert_eq!(points.first().unwrap()[0], 24 * HOUR);
        assert_eq!(points.last().unwrap()[0], now);
    }
}

fn install_guard(env: &mut oxidepm_runtime_testkit::Env, settings: &str) {
    fs::write(env.adapter_state_dir("guard").join("config.toml"), settings).unwrap();
    env.install(&oxidepm_runtime_testkit::Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
}

fn acquire(env: &oxidepm_runtime_testkit::Env, lane: &str) -> oxidepm_runtime_testkit::Run {
    env.cli(&[
        "guard",
        "gate",
        "acquire",
        "--project",
        "work",
        "--class",
        "build",
        "--lane",
        lane,
    ])
}

#[test]
fn gate_reports_the_soft_floor_for_its_lane() {
    let mut env = oxidepm_runtime_testkit::Env::bare(&[]);
    let state_dir = env.adapter_state_dir("guard");
    install_guard(
        &mut env,
        &format!(
            r#"
            [mounts]
            scratch = {:?}
            [floors.thresholds."disk_free_bytes.scratch"]
            warn_exit = 2305843009213693952
            warn_enter = 1152921504606846976
            freeze_exit = 2
            freeze_enter = 1
            [ledger.lanes.work]
            roots = ['/srv/build']
            mount = 'scratch'
            [slot_rules.build]
            min_slots = 1
            max_slots = 1
            "#,
            state_dir,
        ),
    );
    let held = acquire(&env, "work");
    assert_eq!(held.code, 10, "{}", held.all());
    assert!(
        held.stdout.contains("reason=disk_soft_floor_scratch"),
        "{}",
        held.all()
    );
    let queue = env.cli(&["guard", "gate", "queue", "--json"]);
    assert_eq!(queue.code, 0, "{}", queue.all());
    let json: serde_json::Value = serde_json::from_str(&queue.stdout).unwrap();
    assert_eq!(
        json["result"]["queue"][0]["reason"],
        "disk_soft_floor_scratch"
    );

    let other = acquire(&env, "other");
    assert_eq!(other.code, 0, "{}", other.all());
}

struct At(std::time::Instant);

impl oxidepm_adapter_guard::Clock for At {
    fn now(&self) -> std::time::Instant {
        self.0
    }
}

struct Free(u64);

impl oxidepm_adapter_guard::Sampler for Free {
    fn sample(&self) -> std::io::Result<oxidepm_adapter_guard::Sample> {
        use oxidepm_adapter_guard::sample::{disk_metric, MetricValue, Reading};

        Ok([(
            disk_metric("scratch"),
            Reading::Value(MetricValue::Bytes(self.0)),
        )]
        .into())
    }
}

const LANE_FLOOR: &str = "
    minimum_dwell_seconds = 2
    release_spacing_seconds = 2
    [mounts]
    scratch = '/srv'
    [floors.disk_free_min_bytes]
    scratch = 1000
    [ledger.lanes.work]
    roots = ['/srv/build']
    mount = 'scratch'
    [slot_rules.build]
    min_slots = 1
    max_slots = 1
";

#[test]
fn a_ticket_waits_for_the_mount_to_exit_hysteresis() {
    use std::time::{Duration, Instant};

    use oxidepm_time::Timestamp;
    use oxidepm_adapter_guard::config::Config;
    use oxidepm_adapter_guard::floors::{Evaluator, GuardLevel, Snapshot};
    use oxidepm_adapter_guard::gate::{Env, Gate, ProjectCaps, Request};

    let config = Config::parse(LANE_FLOOR).unwrap();
    let start = Instant::now();
    let mut evaluator = Evaluator::new(&config, Snapshot::default(), &At(start)).unwrap();
    let mut gate = Gate::new(&config);
    let mut submitted = None;

    for (second, free, waiting) in [
        (0, 1099, true),
        (1, 1200, true),
        (2, 1199, true),
        (3, 1200, false),
    ] {
        evaluator.refresh(&At(start + Duration::from_secs(second)), &Free(free));
        let status = evaluator.status();
        let lane_hold_reason = |lane: &str| status.paused_lanes.get(lane).map(String::as_str);
        let env = Env {
            slots: &status.slots,
            project_caps: &ProjectCaps::default(),
            frozen: status.state == GuardLevel::Freeze,
            hold_reason: &|_| None,
            lane_hold_reason: &lane_hold_reason,
        };
        let now = Timestamp::from_unix(1_900_000_000 + second as i64, 0).unwrap();
        let id = submitted.get_or_insert_with(|| {
            gate.submit(
                Request {
                    project: "work".into(),
                    class: "build".into(),
                    weight: 1,
                    tags: Vec::new(),
                    lane: Some("work".into()),
                    label: String::new(),
                    log_path: None,
                    lease_seconds: None,
                    retry: None,
                    mutex: None,
                },
                now,
                &env,
            )
            .unwrap()
            .id
        });
        gate.tick(now, &env);
        let snapshot = gate.snapshot();
        if waiting {
            assert_eq!(snapshot.queued.len(), 1, "at second {second}");
            assert_eq!(snapshot.queued[0].ticket.id, *id);
            assert_eq!(
                snapshot.queued[0].reason.as_deref(),
                Some("disk_soft_floor_scratch")
            );
        } else {
            assert!(snapshot.queued.is_empty());
            assert_eq!(snapshot.running[0].id, *id);
        }
    }
}

#[test]
fn hard_floor_is_published_and_audited_and_the_series_flushes() {
    use oxidepm_runtime_testkit::{wait_for, Env};
    use serde_json::{json, Value};

    fn result(env: &Env, args: &[&str]) -> Value {
        let call = env.cli(args);
        assert_eq!(call.code, 0, "{}", call.all());
        serde_json::from_str::<Value>(&call.stdout).unwrap()["result"].clone()
    }

    let mut env = Env::bare(&[]);
    let state_dir = env.adapter_state_dir("guard");
    let root = state_dir.join("build-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("artifact"), [0; 4096]).unwrap();
    install_guard(
        &mut env,
        &format!(
            r#"
            sample_interval_seconds = 1
            minimum_dwell_seconds = 1
            [mounts]
            scratch = '/proc/meminfo'
            [floors.disk_free_min_bytes]
            scratch = 1000
            [ledger.lanes.work]
            roots = [{:?}]
            mount = 'scratch'
            [slot_rules.build]
            min_slots = 1
            max_slots = 1
            "#,
            root,
        ),
    );
    let path = state_dir.join("status.v1.json");
    let published = || -> Value {
        fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    };
    assert!(wait_for(15, || published()["metrics"]
        ["disk_free_bytes.scratch"]["state"]
        == "freeze"));
    let public = published();
    let lane_reason = json!({"work": "disk_hard_floor_scratch"});
    assert_eq!(
        public["metrics"]["disk_free_bytes.scratch"]["critical"],
        true
    );
    assert_eq!(public["paused_lanes"], lane_reason);
    let forecast = &public["forecast"]["scratch"];
    assert_eq!(forecast["floor_bytes"], 1100);
    assert_eq!(forecast["hard_floor_bytes"], 1000);
    assert_eq!(forecast["free_bytes"], 0);
    assert!(forecast.get("hours_to_floor").unwrap().is_null());

    let held = acquire(&env, "work");
    assert_eq!(held.code, 10, "{}", held.all());
    assert!(
        held.stdout.contains("reason=disk_hard_floor_scratch"),
        "{}",
        held.all()
    );

    let status = result(&env, &["guard", "status", "--json"]);
    assert_eq!(
        status["metrics"]["disk_free_bytes.scratch"]["critical"],
        true
    );
    assert_eq!(status["paused_lanes"], lane_reason);
    assert_eq!(status["forecast"], public["forecast"]);
    assert_eq!(status["public"]["forecast"], public["forecast"]);
    let ledger = result(&env, &["guard", "ledger", "--forecast", "--json"]);
    assert_eq!(ledger["forecast"], public["forecast"]);
    let explain = env.cli(&["guard", "explain"]);
    let forecast_text = env.cli(&["guard", "ledger", "--forecast"]);
    let line = forecast["line"].as_str().unwrap();
    for call in [explain, forecast_text] {
        assert_eq!(call.code, 0, "{}", call.all());
        assert!(
            call.stdout.lines().any(|text| text == line),
            "{}",
            call.all()
        );
    }

    let notes = || {
        fs::read_to_string(env.home.join("audit/audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["adapter"]["name"] == "guard" && line["phase"] == "note")
            .count()
    };
    assert!(wait_for(10, || notes() == 1));
    assert!(wait_for(10, || published()["written_at"] != public["written_at"]));
    assert_eq!(notes(), 1);

    assert!(wait_for(10, || {
        result(&env, &["guard", "ledger", "--lane", "work", "--json"])["lanes"]["work"]["figure"]
            ["reach"]
            == "ok"
    }));
    let disable = env.cli(&["adapter", "disable", "guard"]);
    assert_eq!(disable.code, 0, "{}", disable.all());
    let series_path = state_dir.join("series.json");
    assert!(wait_for(10, || series_path.is_file()));
    let saved: Value = serde_json::from_slice(&fs::read(&series_path).unwrap()).unwrap();
    assert_eq!(saved["mounts"]["scratch"][0][1], 0);
    assert!(saved["lanes"]["work"][0][1].as_u64().unwrap() > 0);
}

#[test]
fn hard_floor_notes_are_spaced_per_mount_across_restart() {
    use std::time::{Duration, Instant};

    use oxidepm_time::{SignedDuration, Timestamp};
    use oxidepm_adapter_guard::config::Config;
    use oxidepm_adapter_guard::floors::Evaluator;
    use oxidepm_adapter_guard::state::State;

    let config = Config::parse(LANE_FLOOR).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let start = Instant::now();
    let wall = Timestamp::from_unix(1_900_000_000, 0).unwrap();
    let mut state = State::read(dir.path()).unwrap();
    let mut evaluator = Evaluator::new(&config, state.snapshot(), &At(start)).unwrap();
    let mut sample = |second, free| {
        let crossings = evaluator.refresh(&At(start + Duration::from_secs(second)), &Free(free));
        state
            .save_sample(
                dir.path(),
                evaluator.snapshot(),
                crossings,
                wall + SignedDuration::from_secs(second as i64),
            )
            .unwrap()
    };
    let event = ["mount scratch crossed its hard disk floor"];
    assert!(sample(0, 900).is_empty());
    assert_eq!(sample(2, 900), event);
    assert!(sample(4, 900).is_empty());
    assert!(sample(6, 1100).is_empty());
    assert!(sample(8, 900).is_empty());
    assert!(sample(10, 1100).is_empty());

    let mut restored = State::read(dir.path()).unwrap();
    let mut evaluator = Evaluator::new(
        &config,
        restored.snapshot(),
        &At(start + Duration::from_secs(10)),
    )
    .unwrap();
    let mut sample = |second, free, extra_mount| {
        let mut crossings =
            evaluator.refresh(&At(start + Duration::from_secs(second)), &Free(free));
        if extra_mount {
            crossings.push("second".into());
        }
        restored
            .save_sample(
                dir.path(),
                evaluator.snapshot(),
                crossings,
                wall + SignedDuration::from_secs(second as i64),
            )
            .unwrap()
    };
    assert_eq!(
        sample(12, 900, true),
        ["mount second crossed its hard disk floor"]
    );
    assert!(sample(30, 1100, false).is_empty());
    assert_eq!(sample(32, 900, false), event);
}

#[test]
fn the_forecast_samples_even_between_floor_checks() {
    use oxidepm_runtime_testkit::{wait_for, Env};
    use serde_json::Value;

    let mut env = Env::bare(&[]);
    let state_dir = env.adapter_state_dir("guard");
    install_guard(
        &mut env,
        r#"
        sample_interval_seconds = 3600
        [mounts]
        scratch = '/proc/meminfo'
        [forecast]
        interval_seconds = 1
        "#,
    );
    let path = state_dir.join("series.json");
    assert!(
        wait_for(25, || path.is_file()),
        "forecast did not save ten samples"
    );
    let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let points = saved["mounts"]["scratch"].as_array().unwrap();
    assert!(points.len() >= 10);
    assert!(points.iter().all(|point| point[1] == 0));
}

#[test]
fn predicts_with_an_hour_window_between_samples() {
    let mut series = Series::new(ForecastConfig {
        interval_seconds: 700,
        window_hours: 1,
        retain_days: 1,
    });
    for second in (0..=4200).step_by(700) {
        series.record_mount("scratch", second, 10_000 - second as u64);
    }
    let floors = DiskFloors {
        soft_bytes: 1000,
        hard_bytes: 500,
    };
    let forecast = series.forecast("scratch", 4300, 5700, floors, []);
    let predicted = forecast.hours_to_floor.expect("a full hour of history");
    assert!((predicted - 4700.0 / 3600.0).abs() < 0.001, "{predicted}");
}
