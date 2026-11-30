use std::fs;
use std::time::{Duration, Instant};

use chrono::{TimeZone, Utc};
use oxidepm_adapter_proto::messages::EventParams;
use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::delta::Engine;
use oxidepm_adapter_sentinel::rules::logpat::{Action, LogRules};
use oxidepm_adapter_sentinel::store::Store;
use serde_json::{json, Value};

const NOW: u64 = 1_800_000_000_000;

fn event(app: u32, name: &str, lines: &[(u64, u64, &str)]) -> EventParams {
    let lines: Vec<_> = lines
        .iter()
        .map(|(seq, at, line)| {
            json!({
                "seq": seq, "ts": Utc.timestamp_millis_opt(*at as i64).unwrap(),
                "line": line, "stream": "stdout", "level": "unknown", "untrusted": true,
            })
        })
        .collect();
    serde_json::from_value(json!({
        "seq": lines[0]["seq"], "at": "2030-01-01T00:00:00Z", "family": "log", "kind": "lines",
        "app": {"id": app, "name": name}, "data": {"lines": lines},
    }))
    .unwrap()
}

fn config(pattern: &str, count: usize, window: u64, debounce: u64, action: &str) -> Config {
    Config::parse(&format!(
        "debounce_ms = 0\nrate_limit_secs = 0\n[[log_rules]]\nname = 'sample'\n{pattern}\n\
         apps = ['worker', 'second']\ncount = {count}\nwindow_secs = {window}\n\
         debounce_secs = {debounce}\naction = '{action}'\n"
    ))
    .unwrap()
}

#[test]
fn literal_uses_capture_window_and_counts_each_app_independently() {
    let config = config("literal = 'queue is full'", 2, 2, 0, "flag");
    let mut rules = LogRules::new(&config).unwrap();
    assert!(rules
        .batch(event(5, "other", &[(1, NOW, "queue is full")]), NOW)
        .is_empty());
    assert!(rules
        .batch(event(7, "worker", &[(1, NOW, "queue is full")]), NOW)
        .is_empty());
    assert!(rules
        .batch(
            event(8, "second", &[(1, NOW + 1000, "queue is full")]),
            NOW + 1000,
        )
        .is_empty());
    let later = NOW + 3000;
    assert!(rules
        .batch(event(7, "worker", &[(2, later, "queue is full")]), later)
        .is_empty());
    let hits = rules.batch(
        event(
            7,
            "worker",
            &[(2, later, "queue is full"), (3, later + 1, "queue is full")],
        ),
        later + 1,
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].action, Action::Flag);
    assert_eq!(hits[0].evidence[0].id, format!("log:7:2:{later}"));
    assert_eq!(hits[0].evidence[1].id, format!("log:7:3:{}", later + 1));
    let mut engine = Engine::default();
    hits[0].observe(&mut engine, later + 1, config.policy(), None);
    assert_eq!(engine.items().count(), 1);
    assert!(engine.due(later + 1, config.policy()).is_empty());
    assert!(engine.due(later + 2001, config.policy()).is_empty());
    assert_eq!(engine.items().count(), 0);
}

#[test]
fn regex_matches_debounces_and_uses_the_notification_ledger() {
    let config = config(r"regex = '^failed job [0-9]+$'", 1, 1, 4, "notify");
    let mut rules = LogRules::new(&config).unwrap();
    let first = rules.batch(
        event(
            7,
            "worker",
            &[(1, NOW, "job failed"), (2, NOW, "failed job 23")],
        ),
        NOW,
    );
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].action, Action::Notify);
    let mut engine = Engine::default();
    first[0].observe(&mut engine, NOW, config.policy(), None);
    assert_eq!(engine.due(NOW, config.policy()).len(), 1);
    assert_eq!(engine.due(NOW + 1000, config.policy()).len(), 1);
    assert!(rules
        .batch(
            event(7, "worker", &[(3, NOW + 2000, "failed job 22")]),
            NOW + 2000,
        )
        .is_empty());
    assert_eq!(
        rules
            .batch(
                event(7, "worker", &[(4, NOW + 4000, "failed job 21")]),
                NOW + 4000,
            )
            .len(),
        1
    );
}

#[test]
fn built_in_rules_are_disabled_individually_until_enabled() {
    let lines = &[
        (1, NOW, "Waiting for authentication"),
        (2, NOW, "Please log in"),
        (3, NOW, "Open this URL"),
        (4, NOW, "Please log in"),
        (5, NOW, "HTTP 429"),
        (6, NOW, "Waiting for input"),
    ];
    assert!(LogRules::new(&Config::default())
        .unwrap()
        .batch(event(7, "worker", lines), NOW)
        .is_empty());
    let config = Config::parse(
        "[log_pack.authentication]\nenabled = true\napps = ['worker']\n\
         [log_pack.login_loop]\nenabled = true\napps = ['worker']\n\
         [log_pack.quota]\nenabled = true\napps = ['worker']\n\
         [log_pack.stuck_prompt]\nenabled = true\napps = ['worker']\n",
    )
    .unwrap();
    let hits = LogRules::new(&config)
        .unwrap()
        .batch(event(7, "worker", lines), NOW);
    let names: Vec<_> = hits.iter().map(|hit| hit.key.kind.as_str()).collect();
    assert_eq!(
        names,
        [
            "log_pattern:authentication",
            "log_pattern:login-loop",
            "log_pattern:quota",
            "log_pattern:stuck-prompt"
        ]
    );
    assert_eq!(hits[1].evidence.len(), 3);
}

#[test]
fn untrusted_text_stays_out_of_items_and_alerts() {
    let config = config("literal = 'Waiting for authentication'", 1, 1, 0, "notify");
    let mut rules = LogRules::new(&config).unwrap();
    let state = tempfile::tempdir().unwrap();
    let mut store = Store::open(state.path()).unwrap();
    let mut rng = 17u32;
    for n in 1_u64..=64 {
        let at = NOW + n * 2000;
        let mut text = "Waiting for authentication\nprivate-value\u{1b}[31m\u{2028}".to_string();
        for _ in 0..60 {
            rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
            text.push(char::from((rng >> 24) as u8));
        }
        let oversized = format!("{}{}", text, "界".repeat(800));
        let matches = rules.batch(
            event(
                7,
                "worker",
                &[(n * 2, at, &oversized), (n * 2 + 1, at, &text)],
            ),
            at,
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches[0].evidence[0].id,
            format!("log:7:{}:{at}", n * 2 + 1)
        );
        store.write_log_evidence(&matches[0].evidence).unwrap();
        store.update(at - 1, config.policy(), |_| ()).unwrap();
        store
            .update(at, config.policy(), |engine| {
                matches[0].observe(engine, at, config.policy(), None);
            })
            .unwrap();
        let item = store.engine().items().next().unwrap().0;
        assert_eq!(item.sample.label, "worker");
        assert_eq!(item.sample.detail, None);
        assert!(!store.records().is_empty());
    }
    for name in ["items.json", "sent.jsonl"] {
        let content = fs::read_to_string(state.path().join(name)).unwrap();
        for text in [
            "private-value",
            "Waiting for authentication",
            "snippet",
            "[31m",
        ] {
            assert!(!content.contains(text), "{name} contains {text}");
        }
    }
    let evidence = fs::read_to_string(state.path().join("log-evidence.jsonl")).unwrap();
    assert_eq!(evidence.lines().count(), 64);
    for line in evidence.lines() {
        let record: Value = serde_json::from_str(line).unwrap();
        let snippet = record["snippet"].as_str().unwrap();
        assert_eq!(snippet, "Waiting for authentication [redacted]");
        assert!(snippet.chars().count() <= 120 && !snippet.chars().any(char::is_control));
    }
}

#[test]
fn nested_repetition_finishes_within_the_line_limit() {
    let config = config(r"regex = '^(a+)+$'", 1, 1, 0, "flag");
    let mut rules = LogRules::new(&config).unwrap();
    let start = Instant::now();
    let input = format!("{}!", "a".repeat(1023));
    assert!(rules
        .batch(event(7, "worker", &[(1, NOW, &input)]), NOW)
        .is_empty());
    assert_eq!(
        rules
            .batch(event(7, "worker", &[(2, NOW, "aaaa")]), NOW)
            .len(),
        1
    );
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn rejects_invalid_log_rule_configuration() {
    for (pattern, count) in [
        (r"regex = '(?=abc)'", 1),
        ("literal = ''", 1),
        ("literal = 'abc'\nregex = 'abc'", 1),
        ("literal = 'abc'", 0),
        ("literal = 'abc'", 33),
    ] {
        assert!(LogRules::new(&config(pattern, count, 1, 0, "flag")).is_err());
    }
}
