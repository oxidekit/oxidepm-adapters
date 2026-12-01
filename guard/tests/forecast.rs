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
