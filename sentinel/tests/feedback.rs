use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::delta::{
    Engine, Feedback, Key, Policy, Reading, Sample, Severity, Subject, Transition,
};
use oxidepm_adapter_sentinel::store::Store;

const MARKED_AT: u64 = 1_001;
const WINDOW: u64 = 86_400_000;
const EXPIRES: u64 = MARKED_AT + WINDOW;

fn policy() -> Policy {
    Config::parse("debounce_ms = 0\nrate_limit_secs = 0")
        .unwrap()
        .policy()
}

fn key(id: u32) -> Key {
    Key {
        kind: "crash_loop".into(),
        subject: Subject::App(id),
    }
}

fn sample(severity: Severity, value: u64) -> Sample {
    Sample {
        label: "worker".into(),
        severity,
        value: Reading::Value(value),
        evidence_ids: vec!["event:1".into()],
        detail: None,
    }
}

fn mark_wrong(engine: &mut Engine, key: &Key, now: u64) {
    assert!(engine.feedback(&key.id(), Feedback::Wrong, now, policy()));
}

#[test]
fn wrong_item_is_not_sent_again_inside_the_window() {
    let mut engine = Engine::default();
    engine.observe(key(1), Some(sample(Severity::Warning, 1)), 1_000, policy());
    assert_eq!(engine.due(1_000, policy()).len(), 1);
    mark_wrong(&mut engine, &key(1), MARKED_AT);
    engine.observe(
        key(1),
        Some(sample(Severity::Critical, 9)),
        EXPIRES - 1,
        policy(),
    );
    assert!(engine.due(EXPIRES - 1, policy()).is_empty());
    assert_eq!(engine.deadline(policy()), Some(EXPIRES));
}

#[test]
fn wrong_item_is_sent_again_after_the_window_one_severity_lower() {
    let mut engine = Engine::default();
    engine.observe(key(1), Some(sample(Severity::Critical, 1)), 1_000, policy());
    assert_eq!(engine.due(1_000, policy()).len(), 1);
    mark_wrong(&mut engine, &key(1), MARKED_AT);

    let alerts = engine.due(EXPIRES, policy());
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].transition, Transition::New);
    assert_eq!(alerts[0].item.sample.severity, Severity::Warning);
    let (item, feedback) = engine.items().next().unwrap();
    assert_eq!(feedback, None);
    assert_eq!(item.sample.severity, Severity::Critical);
    assert!(engine.due(EXPIRES + 1, policy()).is_empty());
    assert_eq!(engine.deadline(policy()), None);
}

#[test]
fn the_window_survives_the_item_going_away_and_returning() {
    let mut engine = Engine::default();
    engine.observe(key(1), Some(sample(Severity::Critical, 1)), 1_000, policy());
    assert_eq!(engine.due(1_000, policy()).len(), 1);
    mark_wrong(&mut engine, &key(1), MARKED_AT);

    engine.observe(key(1), None, MARKED_AT + 1, policy());
    assert!(engine.due(MARKED_AT + 1, policy()).is_empty());
    assert!(engine.items().next().is_none());
    engine.observe(
        key(1),
        Some(sample(Severity::Critical, 9)),
        EXPIRES - 1,
        policy(),
    );
    assert_eq!(engine.items().next().unwrap().1, Some(Feedback::Wrong));
    assert!(engine.due(EXPIRES - 1, policy()).is_empty());
    assert_eq!(engine.due(EXPIRES, policy())[0].transition, Transition::New);
}

#[test]
fn the_window_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(1_000, policy(), |engine| {
            engine.observe(key(1), Some(sample(Severity::Critical, 1)), 1_000, policy());
        })
        .unwrap();
    store
        .update(MARKED_AT, policy(), |engine| {
            mark_wrong(engine, &key(1), MARKED_AT);
            engine.observe(key(1), None, MARKED_AT, policy());
        })
        .unwrap();
    drop(store);

    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(EXPIRES - 1, policy(), |engine| {
            engine.observe(
                key(1),
                Some(sample(Severity::Critical, 2)),
                EXPIRES - 1,
                policy(),
            );
        })
        .unwrap();
    assert_eq!(store.records().len(), 1);
    store.update(EXPIRES, policy(), |_| ()).unwrap();
    assert_eq!(store.records().len(), 2);
    assert_eq!(
        store.records()[1].alert.item.sample.severity,
        Severity::Warning
    );
}

#[test]
fn a_critical_item_is_capped_to_warning_only_after_a_wrong_mark() {
    let mut engine = Engine::default();
    for id in [1, 2] {
        engine.observe(
            key(id),
            Some(sample(Severity::Critical, 1)),
            1_000,
            policy(),
        );
    }
    let first = engine.due(1_000, policy());
    assert_eq!(first.len(), 2);
    assert!(first
        .iter()
        .all(|alert| alert.item.sample.severity == Severity::Critical));
    mark_wrong(&mut engine, &key(1), MARKED_AT);
    for id in [1, 2] {
        engine.observe(
            key(id),
            Some(sample(Severity::Critical, 2)),
            EXPIRES,
            policy(),
        );
    }
    let alerts = engine.due(EXPIRES, policy());
    assert_eq!(alerts.len(), 2);
    assert_eq!(alerts[0].item.id, key(1).id());
    assert_eq!(alerts[0].item.sample.severity, Severity::Warning);
    assert_eq!(alerts[1].item.id, key(2).id());
    assert_eq!(alerts[1].item.sample.severity, Severity::Critical);
}

#[test]
fn warning_stays_warning() {
    let mut engine = Engine::default();
    engine.observe(key(1), Some(sample(Severity::Warning, 1)), 1_000, policy());
    assert_eq!(engine.due(1_000, policy()).len(), 1);
    mark_wrong(&mut engine, &key(1), MARKED_AT);
    assert_eq!(
        engine.due(EXPIRES, policy())[0].item.sample.severity,
        Severity::Warning
    );
}

#[test]
fn feedback_policy_can_change_the_window_and_keep_measured_severity() {
    for invalid in [59, 604_801] {
        assert!(Config::parse(&format!("wrong_suppress_secs = {invalid}")).is_err());
    }
    assert!(Config::parse("wrong_suppress_secs = 604800").is_ok());
    assert!(Config::parse("wrong_suppress_sec = 60").is_err());
    let policy = Config::parse(
        "debounce_ms = 0\nrate_limit_secs = 0\nwrong_suppress_secs = 60\nwrong_lowers_severity = false",
    )
    .unwrap()
    .policy();
    let mut engine = Engine::default();
    engine.observe(key(1), Some(sample(Severity::Critical, 1)), 1_000, policy);
    assert_eq!(engine.due(1_000, policy).len(), 1);
    assert!(engine.feedback(&key(1).id(), Feedback::Wrong, MARKED_AT, policy));
    assert!(engine.due(MARKED_AT + 59_999, policy).is_empty());
    let alerts = engine.due(MARKED_AT + 60_000, policy);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].item.sample.severity, Severity::Critical);
}

#[test]
fn an_old_checkpoint_without_memory_loads() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(1_000, policy(), |engine| {
            engine.observe(key(1), Some(sample(Severity::Critical, 1)), 1_000, policy());
        })
        .unwrap();
    drop(store);

    let path = dir.path().join("items.json");
    let mut checkpoint: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    checkpoint["engine"]
        .as_object_mut()
        .unwrap()
        .remove("memory");
    checkpoint.as_object_mut().unwrap().remove("stats");
    std::fs::write(path, serde_json::to_vec(&checkpoint).unwrap()).unwrap();

    let mut store = Store::open(dir.path()).unwrap();
    assert_eq!(store.engine().items().next().unwrap().0.id, key(1).id());
    store.update(2_000, policy(), |_| ()).unwrap();
    assert_eq!(store.records().len(), 1);
}

#[test]
fn memory_is_pruned_and_capped() {
    let mut engine = Engine::default();
    for id in 0..257 {
        let now = MARKED_AT + u64::from(id);
        engine.observe(key(id), Some(sample(Severity::Warning, 1)), now, policy());
        mark_wrong(&mut engine, &key(id), now);
        engine.observe(key(id), None, now, policy());
        assert!(engine.due(now, policy()).is_empty());
    }

    let state = serde_json::to_value(&engine).unwrap();
    let memory = state["memory"].as_object().unwrap();
    assert_eq!(memory.len(), 256);
    assert!(!memory.contains_key(&key(0).id()));
    assert!(memory.contains_key(&key(1).id()));

    assert!(engine.due(EXPIRES + 256, policy()).is_empty());
    assert!(engine.deadline(policy()).is_none());
    let state = serde_json::to_value(&engine).unwrap();
    assert!(state["memory"].as_object().unwrap().is_empty());
}
