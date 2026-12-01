use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::delta::{
    Engine, Feedback, Key, Policy, Reading, Sample, Severity, Subject, Transition,
};
use oxidepm_adapter_sentinel::store::{RuleStats, Store};
use serde_json::{json, Value};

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
fn contents(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn stats_match_the_ledger_before_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let crash = key(1);
    let log = Key {
        kind: "log_pattern:queue-pressure".into(),
        ..key(2)
    };
    store
        .update(1_000, policy(), |engine| {
            engine.observe(
                crash.clone(),
                Some(sample(Severity::Warning, 1)),
                1_000,
                policy(),
            );
            engine.observe(
                log.clone(),
                Some(sample(Severity::Warning, 1)),
                1_000,
                policy(),
            );
        })
        .unwrap();
    store
        .update(2_000, policy(), |engine| {
            engine.observe(
                crash.clone(),
                Some(sample(Severity::Critical, 1)),
                2_000,
                policy(),
            );
        })
        .unwrap();
    store
        .update(3_000, policy(), |engine| {
            engine.observe(crash, None, 3_000, policy());
        })
        .unwrap();
    assert_eq!(
        store.records().last().unwrap().alert.transition,
        Transition::Resolved
    );
    assert!(store
        .feedback(&log.id(), Feedback::Resolved, "", 4_000, policy(), false)
        .unwrap());
    assert!(store
        .feedback(&log.id(), Feedback::Wrong, "", 5_000, policy(), false)
        .unwrap());

    for kind in ["crash_loop", "log_pattern:queue-pressure"] {
        let sent = store
            .records()
            .iter()
            .filter(|record| {
                record.alert.item.key.kind == kind
                    && matches!(
                        record.alert.transition,
                        Transition::New | Transition::Worsening
                    )
            })
            .count() as u64;
        let log_rule = u64::from(kind == log.kind);
        assert_eq!(
            store.stats()[kind],
            RuleStats {
                sent,
                resolved: log_rule,
                wrong: log_rule,
            }
        );
    }
}

#[test]
fn stats_survive_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(1_000, policy(), |engine| {
            for id in 0..120 {
                let mut reading = sample(Severity::Critical, 1);
                reading.evidence_ids.push("x".repeat(1_200));
                engine.observe(key(id), Some(reading), 1_000, policy());
            }
        })
        .unwrap();
    assert!(dir.path().join("sent.jsonl.1").exists());
    assert!(store.records().len() < 120);
    assert!(store
        .feedback(&key(0).id(), Feedback::Wrong, "", 2_000, policy(), false)
        .unwrap());
    drop(store);

    let store = Store::open(dir.path()).unwrap();
    assert!(store.records().len() < 120);
    assert_eq!(
        store.stats()["crash_loop"],
        RuleStats {
            sent: 120,
            resolved: 0,
            wrong: 1,
        }
    );
}

#[test]
fn feedback_note_is_cleaned_and_capped_at_200() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(1_000, policy(), |engine| {
            engine.observe(key(1), Some(sample(Severity::Warning, 1)), 1_000, policy());
        })
        .unwrap();
    let id = key(1).id();
    let note = format!("a\n\t\u{001b}b{}", "é".repeat(250));
    assert!(store
        .feedback(&id, Feedback::Wrong, &note, MARKED_AT, policy(), false)
        .unwrap());
    let record = contents(&dir.path().join("feedback.jsonl"));
    assert_eq!(
        record,
        json!({
            "at": MARKED_AT, "item": id, "kind": "crash_loop", "subject": "worker",
            "verdict": "wrong", "note": format!("ab{}", "é".repeat(198)),
        })
    );
}

#[test]
fn dry_run_writes_no_feedback_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(1_000, policy(), |engine| {
            engine.observe(key(1), Some(sample(Severity::Critical, 1)), 1_000, policy());
        })
        .unwrap();
    let checkpoint = dir.path().join("items.json");
    let ledger = dir.path().join("sent.jsonl");
    let before = fs::read(&checkpoint).unwrap();
    let sent = fs::read(&ledger).unwrap();
    for verdict in [Feedback::Wrong, Feedback::Resolved] {
        assert!(store
            .feedback(&key(1).id(), verdict, "preview", MARKED_AT, policy(), true)
            .unwrap());
    }
    assert!(!store
        .feedback(
            "missing",
            Feedback::Wrong,
            "ignored",
            MARKED_AT,
            policy(),
            false
        )
        .unwrap());
    assert_eq!(store.engine().items().next().unwrap().1, None);
    assert_eq!(store.stats()["crash_loop"].wrong, 0);
    assert_eq!(store.stats()["crash_loop"].resolved, 0);
    assert_eq!(fs::read(&checkpoint).unwrap(), before);
    assert_eq!(fs::read(&ledger).unwrap(), sent);
    assert!(!dir.path().join("feedback.jsonl").exists());
}

#[test]
fn feedback_rotates_and_keeps_private_segments() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(1_000, policy(), |engine| {
            engine.observe(key(1), Some(sample(Severity::Warning, 1)), 1_000, policy());
        })
        .unwrap();
    let id = key(1).id();
    let active = dir.path().join("feedback.jsonl");
    let previous = dir.path().join("feedback.jsonl.1");
    let note = "🦀".repeat(200);
    assert!(store
        .feedback(&id, Feedback::Wrong, &note, MARKED_AT, policy(), false)
        .unwrap());
    let line = fs::read(&active).unwrap();
    let segment = line.repeat(256 * 1024 / line.len());
    fs::write(&active, &segment).unwrap();

    assert!(store
        .feedback(&id, Feedback::Wrong, &note, MARKED_AT + 1, policy(), false)
        .unwrap());
    assert_eq!(contents(&active)["at"], MARKED_AT + 1);
    assert_eq!(fs::read(&previous).unwrap(), segment);
    for path in [active, previous] {
        let meta = fs::metadata(path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(meta.len() <= 256 * 1024);
    }
    let memory = serde_json::to_value(store.engine()).unwrap();
    assert_eq!(
        memory["memory"][&id],
        json!({"count": 2, "until": EXPIRES + 1})
    );
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.stats()["crash_loop"].wrong, 2);
}

#[test]
fn reopening_finishes_an_interrupted_feedback_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(1_000, policy(), |engine| {
            engine.observe(key(1), Some(sample(Severity::Warning, 1)), 1_000, policy());
        })
        .unwrap();
    let id = key(1).id();
    let path = dir.path().join("feedback.jsonl");
    assert!(store
        .feedback(&id, Feedback::Wrong, "first", MARKED_AT, policy(), false)
        .unwrap());
    let offset = fs::metadata(&path).unwrap().len() as usize;
    assert!(store
        .feedback(
            &id,
            Feedback::Resolved,
            "next",
            MARKED_AT + 1,
            policy(),
            false
        )
        .unwrap());
    drop(store);

    let lines = fs::read(&path).unwrap();
    let record: Value = serde_json::from_slice(&lines[offset..]).unwrap();
    let checkpoint = dir.path().join("items.json");
    let mut state = contents(&checkpoint);
    state["pending_feedback"] = json!({"offset": offset, "record": record});
    let interrupted = serde_json::to_vec(&state).unwrap();
    for written in [offset, offset + 5, lines.len()] {
        fs::write(&checkpoint, &interrupted).unwrap();
        fs::write(&path, &lines[..written]).unwrap();
        let preview = Store::preview(dir.path()).unwrap();
        assert_eq!(preview.stats()["crash_loop"].resolved, 1);
        assert_eq!(fs::read(&path).unwrap(), lines[..written]);
        assert_eq!(fs::read(&checkpoint).unwrap(), interrupted);

        let store = Store::open(dir.path()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), lines);
        assert!(contents(&checkpoint)["pending_feedback"].is_null());
        assert_eq!(store.stats()["crash_loop"].resolved, 1);
    }
}
