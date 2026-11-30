use std::io;
use std::path::Path;
use std::time::Duration;

use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::delta::{Engine, Reading, Subject};
use oxidepm_adapter_sentinel::probes::{parse_load, parse_swap, HostProbes, Linux};
use oxidepm_adapter_sentinel::rules::{heartbeat, host, AppPoll};
use serde_json::json;

struct Fixture {
    load: &'static str,
    meminfo: &'static str,
    data_mib: u64,
}

impl HostProbes for Fixture {
    fn load_hundredths(&self) -> io::Result<u64> {
        parse_load(self.load)
    }

    fn swap_percent(&self) -> io::Result<u64> {
        parse_swap(self.meminfo)
    }

    fn available_mib(&self, mount: &Path) -> io::Result<u64> {
        match mount.to_str().unwrap() {
            "/data" => Ok(self.data_mib),
            "/large" => Ok(9999),
            "/missing" => Err(io::ErrorKind::NotFound.into()),
            _ => panic!("unexpected mount {mount:?}"),
        }
    }
}

const THRESHOLDS: &str = r#"
[rules.load]
enabled = true
threshold = 350
[rules.swap]
enabled = true
threshold = 75
[rules.disk]
threshold = 500
[rules.disk.mounts."/data"]
threshold = 600
[rules.disk.mounts."/large"]
"#;

#[test]
fn load_swap_and_disk_evaluate_their_own_readings() {
    let config = Config::parse(THRESHOLDS).unwrap();
    let mut fixture = Fixture {
        load: "3.50 2.00 1.00 3/100 123\n",
        meminfo: "MemTotal: 123 kB\nSwapTotal: 1000 kB\nSwapFree: 250 kB\n",
        data_mib: 599,
    };
    let mut engine = Engine::default();
    host::observe(&fixture, &config.rules, &mut engine, 42, config.policy());
    let items: Vec<_> = engine
        .items()
        .map(|(item, _)| {
            (
                item.id.as_str(),
                item.sample.value.numeric(),
                item.sample.evidence_ids[0].as_str(),
            )
        })
        .collect();
    assert_eq!(
        items,
        [
            ("disk:/data", Some(1), "probe:disk:42:/data"),
            ("load:host", Some(350), "probe:load:42:host"),
            ("swap:host", Some(75), "probe:swap:42:host"),
        ]
    );

    fixture.load = "3.49 2.00 1.00 3/100 123\n";
    fixture.meminfo = "SwapTotal: 0 kB\nSwapFree: 0 kB\n";
    fixture.data_mib = 600;
    host::observe(&fixture, &config.rules, &mut engine, 50, config.policy());
    assert_eq!(engine.items().count(), 0);
}

#[test]
fn probe_errors_surface_as_unknown_with_evidence_until_valid_readings() {
    let config =
        Config::parse(&format!("{THRESHOLDS}\n[rules.disk.mounts.\"/missing\"]\n")).unwrap();
    let mut fixture = Fixture {
        load: "NaN",
        meminfo: "SwapTotal: 100 kB\n",
        data_mib: 999,
    };
    let mut engine = Engine::default();
    host::observe(&fixture, &config.rules, &mut engine, 42, config.policy());
    let items: Vec<_> = engine
        .items()
        .map(|(item, _)| {
            assert_eq!(item.sample.value, Reading::Unknown, "{item:?}");
            assert_eq!(item.sample.evidence_ids.len(), 1);
            (item.id.as_str(), item.sample.detail.as_deref().unwrap())
        })
        .collect();
    assert_eq!(
        items,
        [
            ("disk:/missing", "NotFound"),
            ("load:host", "InvalidData"),
            ("swap:host", "InvalidData"),
        ]
    );

    fixture.load = "5.00";
    fixture.meminfo = "SwapTotal: 100 kB\nSwapFree: 100 kB\n";
    host::observe(&fixture, &config.rules, &mut engine, 70, config.policy());
    assert_eq!(engine.items().count(), 2);
    let load = engine
        .items()
        .find(|(item, _)| item.key.kind == "load")
        .unwrap()
        .0;
    assert_eq!(load.sample.value, Reading::Value(500));
    assert_eq!(load.sample.evidence_ids, ["probe:load:70:host"]);
}

#[test]
fn disabled_or_removed_host_rules_clear_their_own_items() {
    let config = Config::parse(THRESHOLDS).unwrap();
    let probes = Fixture {
        load: "5.00",
        meminfo: "SwapTotal: 100 kB\nSwapFree: 0 kB\n",
        data_mib: 100,
    };
    let mut engine = Engine::default();
    host::observe(&probes, &config.rules, &mut engine, 1, config.policy());
    assert_eq!(engine.items().count(), 3);
    let defaults = Config::default();
    host::observe(&probes, &defaults.rules, &mut engine, 2, defaults.policy());
    assert_eq!(engine.items().count(), 0);
}

#[test]
fn a_hold_does_not_trigger_a_machine_probe_rule() {
    let config = Config::parse(THRESHOLDS).unwrap();
    let mut engine = Engine::default();
    let app_status = json!({"type": "status", "apps": [{
        "spec": {"name": "worker", "adapters": {"sentinel": {}}},
        "state": {"app_id": 9, "status": "stopped"}
    }]});
    let snapshot = json!({"type": "status_snapshot", "apps": [{
        "id": 9, "name": "worker", "state": "stopped", "restarts": 0,
        "hold_reason": "disk check pending approval"
    }]});
    AppPoll::new(app_status, Some(snapshot)).unwrap().apply(
        &mut engine,
        &mut Default::default(),
        &config.rules,
        &Default::default(),
        1,
        config.policy(),
    );
    let probes = Fixture {
        load: "0.80",
        meminfo: "SwapTotal: 100 kB\nSwapFree: 100 kB\n",
        data_mib: 999,
    };
    host::observe(&probes, &config.rules, &mut engine, 1, config.policy());
    let items: Vec<_> = engine.items().map(|(item, _)| item).collect();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].key.subject, Subject::App(9));
    assert_eq!(items[0].key.kind, "held");
    assert_eq!(
        items[0].sample.detail.as_deref(),
        Some("disk check pending approval")
    );
    assert_eq!(items[0].sample.evidence_ids, ["status:1:9"]);
}

#[test]
fn heartbeat_uses_time_since_the_last_successful_poll() {
    let config = Config::parse("[rules.stale_heartbeat]\nthreshold = 3\n").unwrap();
    for (age, expected) in [(2, None), (3, Some(3)), (4, Some(4)), (0, None)] {
        let item = heartbeat::observation(&config, Duration::from_secs(age), 42);
        assert_eq!(item.key.id(), "stale_heartbeat:host");
        assert_eq!(
            item.sample
                .as_ref()
                .and_then(|reading| reading.value.numeric()),
            expected
        );
        if let Some(reading) = item.sample {
            assert_eq!(reading.evidence_ids, ["probe:stale_heartbeat:42:host"]);
        }
    }
    let defaults = Config::parse("poll_interval_secs = 2\n").unwrap();
    assert!(
        heartbeat::observation(&defaults, Duration::from_secs(5), 42)
            .sample
            .is_none()
    );
    assert!(
        heartbeat::observation(&defaults, Duration::from_secs(6), 42)
            .sample
            .is_some()
    );
    let disabled = Config::parse("[rules.stale_heartbeat]\nenabled = false\n").unwrap();
    assert!(
        heartbeat::observation(&disabled, Duration::from_secs(300), 42)
            .sample
            .is_none()
    );
}

#[test]
fn statvfs_reports_a_missing_path_as_a_probe_error() {
    let directory = tempfile::tempdir().unwrap();
    assert!(Linux.available_mib(directory.path()).is_ok());
    assert_eq!(
        Linux
            .available_mib(&directory.path().join("missing"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
}
