use oxidepm_adapter_sentinel::delta::{
    Engine, Key, Policy, Reading, Sample, Severity, Subject, Transition,
};
use Severity::{Critical, Warning};
use Transition::{New, Resolved, Worsening};

const POLICY: Policy = Policy {
    debounce_ms: 10,
    rate_limit_ms: 30,
    value_step: 3,
    wrong_suppress_ms: 86_400_000,
    wrong_lowers_severity: true,
};

fn key(subject: u32) -> Key {
    Key {
        kind: "crash_loop".into(),
        subject: Subject::App(subject),
    }
}

fn sample(subject: u32, severity: Severity, value: u64) -> Sample {
    Sample {
        label: format!("app-{subject}"),
        severity,
        value: Reading::Value(value),
        evidence_ids: vec!["event:1".into()],
        detail: None,
    }
}

#[test]
fn emits_only_stable_transitions() {
    let cases = [
        ("observed", 0, Some((Warning, 10)), &[][..]),
        ("debounced", 10, Some((Warning, 10)), &[New]),
        ("same state", 50, Some((Warning, 10)), &[]),
        ("small increase", 60, Some((Warning, 12)), &[]),
        ("step reached", 70, Some((Warning, 13)), &[]),
        ("worsening", 80, Some((Warning, 13)), &[Worsening]),
        ("severity increased", 85, Some((Critical, 13)), &[]),
        ("rate limited", 95, Some((Critical, 13)), &[]),
        ("rate limit passed", 110, Some((Critical, 13)), &[Worsening]),
        ("recovered", 150, None, &[]),
        ("resolution debounced", 160, None, &[Resolved]),
        ("still recovered", 200, None, &[]),
    ];

    let mut engine = Engine::default();
    for (label, now, state, expected) in cases {
        engine.observe(
            key(1),
            state.map(|(severity, value)| sample(1, severity, value)),
            now,
            POLICY,
        );
        let actual: Vec<_> = engine
            .due(now, POLICY)
            .into_iter()
            .map(|a| a.transition)
            .collect();
        assert_eq!(actual, expected, "{label}");
    }
}

#[test]
fn flapping_inside_debounce_stays_quiet() {
    let mut engine = Engine::default();
    for (now, state) in [(0, true), (5, false), (8, true), (15, false), (30, false)] {
        engine.observe(key(1), state.then(|| sample(1, Warning, 10)), now, POLICY);
        assert!(engine.due(now, POLICY).is_empty(), "at {now}");
    }
}

#[test]
fn rate_limit_is_per_item() {
    let mut engine = Engine::default();
    engine.observe(key(1), Some(sample(1, Warning, 10)), 0, POLICY);
    assert_eq!(engine.due(10, POLICY).len(), 1);
    for subject in [1, 2] {
        engine.observe(
            key(subject),
            Some(sample(subject, Critical, 10)),
            11,
            POLICY,
        );
    }
    assert_eq!(engine.due(21, POLICY).len(), 1);
    assert_eq!(engine.due(39, POLICY).len(), 0);
    assert_eq!(engine.due(40, POLICY).len(), 1);
}

#[test]
fn reopening_the_ledger_does_not_repeat_an_alert() {
    use oxidepm_adapter_sentinel::store::Store;

    let dir = tempfile::tempdir().unwrap();
    for now in [10, 100] {
        let mut store = Store::open(dir.path()).unwrap();
        store
            .update(now, POLICY, |engine| {
                engine.observe(key(1), Some(sample(1, Warning, 10)), now - 10, POLICY);
            })
            .unwrap();
        assert_eq!(store.records().len(), 1);
        assert_eq!(store.records()[0].alert.transition, New);
        assert_eq!(store.engine().items().next().unwrap().0.first_seen, 0);
    }
}

#[test]
fn reopening_finishes_an_interrupted_record() {
    use oxidepm_adapter_sentinel::store::Store;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sent.jsonl");
    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(10, POLICY, |engine| {
            engine.observe(key(1), Some(sample(1, Warning, 10)), 0, POLICY);
        })
        .unwrap();
    drop(store);
    let line = std::fs::read(&path).unwrap();
    std::fs::write(&path, &line[..line.len() / 2]).unwrap();

    for _ in 0..2 {
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(store.records().len(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), line);
    }
}

#[test]
fn rotating_history_keeps_live_items_deduplicated() {
    use std::os::unix::fs::PermissionsExt;

    use oxidepm_adapter_sentinel::store::Store;

    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(10, POLICY, |engine| {
            for subject in 1..=120 {
                let mut reading = sample(subject, Critical, 10);
                reading.evidence_ids.push("x".repeat(1200));
                engine.observe(key(subject), Some(reading), 0, POLICY);
            }
        })
        .unwrap();
    assert!(store.records()[0].sequence > 1);
    let last = store.records().last().unwrap().sequence;
    drop(store);
    for file in ["sent.jsonl", "sent.jsonl.1", "items.json"] {
        let meta = std::fs::metadata(dir.path().join(file)).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        if file.starts_with("sent.jsonl") {
            assert!(meta.len() <= 64 * 1024);
        }
    }
    let mut store = Store::open(dir.path()).unwrap();
    store
        .update(101, POLICY, |engine| {
            engine.observe(key(1), Some(sample(1, Critical, 10)), 101, POLICY);
        })
        .unwrap();
    assert_eq!(store.records().last().unwrap().sequence, last);
}
