use oxidepm_adapter_sentinel::delta::{Engine, Key, Policy, Sample, Severity, Transition};
use Severity::{Critical, Warning};
use Transition::{New, Resolved, Worsening};

const POLICY: Policy = Policy {
    debounce_ms: 10,
    rate_limit_ms: 30,
    value_step: 3,
};

fn key(subject: u32) -> Key {
    Key {
        kind: "crash_loop".into(),
        subject,
    }
}

fn sample(subject: u32, severity: Severity, value: u64) -> Sample {
    Sample {
        label: format!("app-{subject}"),
        severity,
        value,
        evidence_ids: vec!["event:1".into()],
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
