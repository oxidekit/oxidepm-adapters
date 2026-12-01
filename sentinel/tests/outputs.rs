use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::delta::{Key, Policy, Reading, Sample, Severity, Subject};
use oxidepm_adapter_sentinel::store::Store;
use serde_json::{json, Value};

#[path = "support/schema.rs"]
mod schema;

const FEED_SCHEMA: &str = include_str!("../schemas/sentinel-feed.schema.json");

fn policy() -> Policy {
    Config::parse("debounce_ms = 0\nrate_limit_secs = 0")
        .unwrap()
        .policy()
}

fn app(id: u32) -> Key {
    Key {
        kind: "crash_loop".into(),
        subject: Subject::App(id),
    }
}

fn sample(label: &str, severity: Severity, value: u64) -> Sample {
    Sample {
        label: label.into(),
        severity,
        value: Reading::Value(value),
        evidence_ids: vec!["event:1:1000".into()],
        detail: None,
    }
}

fn observe(store: &mut Store, at: u64, key: Key, sample: Sample) {
    store
        .update(at, policy(), |engine| {
            engine.observe(key, Some(sample), at, policy());
        })
        .unwrap();
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn feed_matches_the_schema() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    observe(
        &mut store,
        1_000,
        app(1),
        sample("older", Severity::Warning, 1),
    );
    observe(
        &mut store,
        2_000,
        app(2),
        sample("critical", Severity::Critical, 1),
    );
    observe(
        &mut store,
        3_000,
        app(3),
        sample("newer", Severity::Warning, 1),
    );
    let doc = read(&dir.path().join("feed.json"));
    schema::check(FEED_SCHEMA, &doc);
    assert_eq!(doc["generated_at"], 3_000);
    assert_eq!(doc["counts"], json!({"critical": 1, "warning": 2}));
    assert_eq!(doc["unresolved"], 3);
    assert_eq!(doc["class"], "critical");
    assert_eq!(doc["text"], "3 !");
    assert_eq!(doc["items"][0]["app"], "critical");
    assert_eq!(doc["items"][1]["app"], "older");
    assert_eq!(doc["items"][2]["app"], "newer");
    assert_eq!(doc["items"][1]["age_secs"], 2);
}

#[test]
fn feed_is_replaced_atomically_under_a_read_write_race() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let path = dir.path().join("feed.json");
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (ready, start) = std::sync::mpsc::sync_channel(0);
        let done = &done;
        let path = &path;
        scope.spawn(move || {
            let initial = fs::read(path);
            ready.send(()).unwrap();
            let mut previous: Value = serde_json::from_slice(&initial.unwrap()).unwrap();
            while !done.load(Ordering::Acquire) {
                let doc = read(path);
                assert_eq!(doc["schema"], 1);
                let at = doc["generated_at"].as_u64().unwrap();
                if at != previous["generated_at"].as_u64().unwrap() {
                    assert_eq!(doc["unresolved"], 1);
                    assert_eq!(doc["items"][0]["app"], format!("app-{at}"));
                }
                previous = doc;
            }
        });
        start.recv().unwrap();
        let writer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for at in 1..=100 {
                observe(
                    &mut store,
                    at,
                    app(1),
                    sample(&format!("app-{at}"), Severity::Warning, at),
                );
            }
        }));
        done.store(true, Ordering::Release);
        writer.unwrap();
    });
    assert_eq!(read(&path)["generated_at"], 100);
}

#[test]
fn sanitiser_strips_controls_ansi_osc_bidi_and_zero_width() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let cases = [
        ("   alpha\t\n\u{0000}   beta\u{007f} ", "alpha beta"),
        ("\x1b[38;5;202mhello\x1b[0m", "hello"),
        ("\x1b]0;hidden window title\u{0007}visible", "visible"),
        (
            "\x1b]8;;https://example.invalid\x1b\\link\x1b]8;;\x1b\\",
            "link",
        ),
        ("\u{009b}2Jhello\u{009d}title\u{009c}!", "hello!"),
        ("a\u{202e}\u{2066}\u{200b}\u{200f}\u{feff}b", "ab"),
        ("safe\x1b]unterminated", "safe"),
    ];
    for (index, (input, expected)) in cases.into_iter().enumerate() {
        observe(
            &mut store,
            index as u64,
            app(1),
            sample(input, Severity::Warning, 1),
        );
        let doc = read(&dir.path().join("feed.json"));
        assert_eq!(doc["items"][0]["app"], expected);
    }
    observe(
        &mut store,
        100,
        app(1),
        sample(&"é".repeat(65), Severity::Warning, 1),
    );
    assert_eq!(
        read(&dir.path().join("feed.json"))["items"][0]["app"],
        "é".repeat(64)
    );
}

#[test]
fn output_configuration_checks_its_limits_and_keys() {
    for &(key, min, max) in &[
        ("spool_keep", 16, 4096),
        ("spool_rate_per_kind_per_min", 1, 60),
        ("bar_top_items", 1, 20),
    ] {
        for valid in [min, max] {
            assert!(Config::parse(&format!("[outputs]\n{key} = {valid}")).is_ok());
        }
        for invalid in [min - 1, max + 1] {
            assert!(Config::parse(&format!("[outputs]\n{key} = {invalid}")).is_err());
        }
    }
    assert!(Config::parse("[outputs]\nunknown = 1").is_err());
}
