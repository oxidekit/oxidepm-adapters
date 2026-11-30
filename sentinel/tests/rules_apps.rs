use oxidepm_adapter_proto::messages::EventParams;
use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::delta::{Engine, Severity};
use oxidepm_adapter_sentinel::rules::{lifecycle, remember, AppPoll, Options};
use serde_json::{json, Value};

fn status(state: &str, options: Value) -> Value {
    json!({"type": "status", "apps": [{
        "spec": {"name": "worker", "max_memory_mb": 100, "adapters": {"sentinel": options}},
        "state": {"app_id": 7, "status": state, "pid": 123, "restarts": 3, "memory_bytes": 85 * 1024 * 1024}
    }]})
}

fn snapshot(state: &str) -> Value {
    json!({"type": "status_snapshot", "apps": [{
        "name": "worker", "id": 7, "state": state, "pid": 123, "restarts": 3,
        "seconds_since_output": 900,
        "tree": {"process_count": 4, "cpu_percent": 200.5, "memory_bytes": 1024 * 1024 * 1024}
    }]})
}

fn event(kind: &str, options: Value) -> EventParams {
    serde_json::from_value(json!({
        "seq": 29, "kind": kind, "family": "lifecycle", "at": "2026-01-01T00:00:00Z",
        "app": {"id": 7, "name": "worker", "tags": []},
        "data": {"restarts": 3},
        "options": options
    }))
    .unwrap()
}

#[derive(Default)]
struct Fixture {
    config: Config,
    engine: Engine,
    options: Options,
}

impl Fixture {
    fn poll(&mut self, status: Value, snapshot: Option<Value>, now: u64) {
        AppPoll::new(status, snapshot).unwrap().apply(
            &mut self.engine,
            &mut self.options,
            &self.config.rules,
            &Default::default(),
            now,
            self.config.policy(),
        );
    }

    fn items(&self) -> Vec<(&str, u64, Severity)> {
        self.engine
            .items()
            .map(|(item, _)| {
                (
                    item.key.kind.as_str(),
                    item.sample.value.numeric().unwrap(),
                    item.sample.severity,
                )
            })
            .collect()
    }

    fn evidence(&self) -> Vec<&str> {
        self.engine
            .items()
            .flat_map(|(item, _)| item.sample.evidence_ids.iter().map(String::as_str))
            .collect()
    }
}

#[test]
fn crash_loop_uses_the_lifecycle_sequence_and_recovers_on_restart() {
    let mut fixture = Fixture::default();
    for kind in ["crash_loop", "restarted"] {
        lifecycle::event(&event(kind, json!({})), &fixture.config.rules, 1)
            .unwrap()
            .apply(&mut fixture.engine, 1, fixture.config.policy());
        if kind == "crash_loop" {
            assert_eq!(fixture.items(), [("crash_loop", 3, Severity::Critical)]);
            assert_eq!(fixture.evidence(), ["event:29:1"]);
        } else {
            assert!(fixture.items().is_empty());
        }
    }

    let mut errored = status("errored", json!({}));
    errored["apps"][0]["state"]["last_error"] = json!("crash loop: 3 exits in 60 s");
    fixture.poll(errored, Some(snapshot("errored")), 2);
    assert_eq!(fixture.items(), [("crash_loop", 3, Severity::Critical)]);
    assert_eq!(fixture.evidence(), ["status:2:7"]);
}

#[test]
fn tree_usage_and_memory_limit_use_their_own_fields_and_thresholds() {
    let mut fixture = Fixture::default();
    let spec = status("running", json!({"quiet":"<redacted>"}));
    fixture.poll(spec.clone(), Some(snapshot("running")), 1);
    assert_eq!(
        fixture.items(),
        [
            ("memory_limit_near", 85, Severity::Warning),
            ("tree_cpu", 200, Severity::Warning),
            ("tree_ram", 1024, Severity::Warning)
        ]
    );
    assert_eq!(fixture.evidence(), ["status:1:7"; 3]);

    fixture.config = Config::parse(
        "[rules.tree_cpu]\nthreshold = 201\n[rules.tree_ram]\nenabled = false\n[rules.memory_limit_near]\nthreshold = 86\n",
    ).unwrap();
    fixture.poll(spec, Some(snapshot("running")), 2);
    assert!(fixture.items().is_empty());
}

#[test]
fn stuck_uses_the_current_capture_age_and_per_app_options() {
    let mut fixture = Fixture::default();
    let spec = status(
        "running",
        json!({"stuck_after_secs":"<redacted>", "quiet":"<redacted>"}),
    );
    let mut live = snapshot("running");
    live["apps"][0]["seconds_since_output"] = json!(2);
    for (options, expected) in [
        (json!({}), false),
        (json!({"stuck_after_secs": 3, "quiet": false}), false),
        (json!({"stuck_after_secs": 2, "quiet": false}), true),
        (json!({"stuck_after_secs": 2, "quiet": true}), false),
    ] {
        remember(&event("started", options), &mut fixture.options);
        fixture.poll(spec.clone(), Some(live.clone()), 3);
        assert_eq!(
            fixture.items().iter().any(|(kind, _, _)| *kind == "stuck"),
            expected
        );
    }
}

#[test]
fn probe_gap_preserves_the_last_observation_until_real_recovery() {
    let mut fixture = Fixture::default();
    let spec = status("running", json!({}));
    fixture.poll(spec.clone(), Some(snapshot("running")), 1);
    assert_eq!(fixture.items().len(), 4);
    let mut missing_metrics = snapshot("running");
    missing_metrics["apps"][0]["tree"]["process_count"] = json!(0);
    missing_metrics["apps"][0]["seconds_since_output"] = Value::Null;
    for reading in [
        None,
        Some(json!({"type": "error"})),
        Some(json!({"type": "status_snapshot", "apps": []})),
        Some(missing_metrics),
    ] {
        fixture.poll(spec.clone(), reading, 2);
        assert_eq!(fixture.items().len(), 4);
        assert!(fixture.evidence().contains(&"status:1:7"));
    }

    fixture.poll(
        json!({"type": "status", "apps": []}),
        Some(snapshot("running")),
        3,
    );
    assert!(fixture.items().is_empty());
}

#[test]
fn app_health_follows_unhealthy_state_and_recovery() {
    let mut fixture = Fixture::default();
    fixture.poll(status("unhealthy", json!({})), None, 1);
    assert!(fixture
        .items()
        .contains(&("unhealthy", 1, Severity::Warning)));
    fixture.poll(status("running", json!({})), None, 2);
    assert!(!fixture
        .items()
        .iter()
        .any(|(kind, _, _)| *kind == "unhealthy"));
}

#[test]
fn a_hold_or_dependency_wait_is_an_app_item_with_its_reason() {
    for (state, field, reason, value) in [
        ("stopped", "hold_reason", "maintenance", 2),
        ("waiting", "wait_reason", "waiting for database", 1),
    ] {
        let mut fixture = Fixture::default();
        let mut live = snapshot(state);
        live["apps"][0][field] = json!(reason);
        fixture.poll(status(state, json!({})), Some(live), 1);
        assert_eq!(fixture.items(), [("held", value, Severity::Warning)]);
        assert_eq!(fixture.evidence(), ["status:1:7"]);
        assert_eq!(
            fixture
                .engine
                .items()
                .next()
                .unwrap()
                .0
                .sample
                .detail
                .as_deref(),
            Some(reason)
        );
        fixture.poll(status(state, json!({})), Some(snapshot(state)), 2);
        if state == "stopped" {
            assert!(fixture.items().is_empty());
        }
    }
}
