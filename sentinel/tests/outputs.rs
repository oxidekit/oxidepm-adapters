use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::delta::{Key, Policy, Reading, Sample, Severity, Subject};
use oxidepm_adapter_sentinel::store::Store;
use serde_json::{json, Value};

#[path = "support/schema.rs"]
mod schema;

const ALERT_SCHEMA: &str = include_str!("../schemas/sentinel-alert.schema.json");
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

fn open(path: &Path, options: &str, now: u64) -> Store {
    let config = Config::parse(options).unwrap();
    Store::open_with_outputs(path, config.outputs, now).unwrap()
}

fn spool_names(state: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(state.join("alerts"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "snapshot.json")
        .collect();
    names.sort();
    names
}

fn spool_path(state: &Path, sequence: u64) -> std::path::PathBuf {
    state.join(format!("alerts/{sequence:020}.json"))
}

#[test]
fn spool_record_matches_the_schema_and_is_under_2_kib() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let mut sample = sample("worker\x1b[0m", Severity::Critical, 3);
    sample.evidence_ids = (1..=32)
        .map(|seq| format!("log:{}:{seq}:{}", u32::MAX, "é".repeat(96)))
        .collect();
    let first_evidence = sample.evidence_ids[0].chars().take(96).collect::<String>();
    sample.value = Reading::Unknown;
    observe(&mut store, 1_000, app(7), sample);
    let bytes = fs::read(spool_path(dir.path(), 1)).unwrap();
    assert!(bytes.len() <= 2 * 1024);
    let doc: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(doc["schema"], 1);
    schema::check(ALERT_SCHEMA, &doc);
    assert_eq!(doc["delivery_id"], "1");
    assert_eq!(doc["transition"], "NEW");
    assert_eq!(doc["item"], "crash_loop:7");
    assert_eq!(doc["kind"], "crash_loop");
    assert_eq!(doc["severity"], "critical");
    assert_eq!(doc["app"], "worker");
    assert_eq!(doc["reading"], Value::Null);
    assert_eq!(doc["evidence"][0], first_evidence);
    assert_eq!(doc["at"], 1_000);
    assert_eq!(
        fs::read(dir.path().join("inbox/id-7.jsonl")).unwrap(),
        bytes
    );
}

#[test]
fn spool_directory_inode_is_stable_across_commits() {
    use std::os::unix::fs::MetadataExt as _;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("alerts");
    let mut store = Store::open(dir.path()).unwrap();
    let inode = fs::metadata(&path).unwrap().ino();
    for value in 1..=10 {
        observe(
            &mut store,
            value,
            app(1),
            sample("worker", Severity::Warning, value),
        );
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    }
    drop(store);
    let _store = Store::open(dir.path()).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
}

#[test]
fn spool_names_and_modes_are_private() {
    use std::os::unix::fs::MetadataExt as _;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut store = Store::open(path).unwrap();
    observe(
        &mut store,
        1,
        app(1),
        sample("worker", Severity::Warning, 1),
    );
    assert_eq!(spool_names(path), ["00000000000000000001.json"]);
    for file in [
        spool_path(path, 1),
        path.join("alerts/snapshot.json"),
        path.join("feed.json"),
        path.join("inbox/worker.jsonl"),
    ] {
        let meta = fs::symlink_metadata(file).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o7777, 0o600);
    }
    for directory in ["alerts", "inbox"] {
        let meta = fs::symlink_metadata(path.join(directory)).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.mode() & 0o7777, 0o700);
    }
}

#[test]
fn spool_retention_keeps_the_newest_records() {
    let dir = tempfile::tempdir().unwrap();
    let options = "[outputs]\nspool_keep = 16\nspool_rate_per_kind_per_min = 60";
    let mut store = open(dir.path(), options, 0);
    for value in 1..=24 {
        observe(
            &mut store,
            value,
            app(1),
            sample("worker", Severity::Warning, value),
        );
    }
    let expected: Vec<_> = (9..=24).map(|seq| format!("{seq:020}.json")).collect();
    assert_eq!(spool_names(dir.path()), expected);
    drop(store);
    let _store = open(dir.path(), options, 25);
    assert_eq!(spool_names(dir.path()), expected);
}

#[test]
fn snapshot_json_is_reserved_and_not_counted_as_a_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(
        dir.path(),
        "[outputs]\nspool_keep = 16\nspool_rate_per_kind_per_min = 60",
        0,
    );
    for value in 1..=16 {
        observe(
            &mut store,
            value,
            app(1),
            sample("worker", Severity::Warning, value),
        );
    }
    assert_eq!(spool_names(dir.path()).len(), 16);
    let mut feed = read(&dir.path().join("feed.json"));
    let object = feed.as_object_mut().unwrap();
    for key in ["text", "class", "tooltip"] {
        assert!(object.remove(key).is_some());
    }
    assert_eq!(read(&dir.path().join("alerts/snapshot.json")), feed);
}

#[test]
fn rate_cap_counts_dropped_records() {
    let dir = tempfile::tempdir().unwrap();
    let options = "[outputs]\nspool_rate_per_kind_per_min = 2\nspool_keep = 16";
    let mut store = open(dir.path(), options, 0);
    for value in 1..=3 {
        observe(
            &mut store,
            1_000 * value,
            app(1),
            sample("worker", Severity::Warning, value),
        );
    }
    for id in 2..=17 {
        let key = Key {
            kind: format!("rule_{id}"),
            ..app(id)
        };
        observe(
            &mut store,
            4_000,
            key,
            sample("other", Severity::Warning, 1),
        );
    }
    assert_eq!(spool_names(dir.path()).len(), 16);
    assert!(!spool_path(dir.path(), 1).exists());
    assert!(!spool_path(dir.path(), 2).exists());
    assert!(!spool_path(dir.path(), 3).exists());
    drop(store);

    let mut store = open(dir.path(), options, 5_000);
    observe(
        &mut store,
        60_999,
        app(1),
        sample("worker", Severity::Warning, 4),
    );
    assert!(!spool_path(dir.path(), 20).exists());
    assert_eq!(read(&dir.path().join("feed.json"))["dropped_by_rate"], 2);
    observe(
        &mut store,
        61_000,
        app(1),
        sample("worker", Severity::Warning, 5),
    );
    assert!(spool_path(dir.path(), 21).exists());
    assert_eq!(read(&dir.path().join("feed.json"))["dropped_by_rate"], 2);
    assert_eq!(store.dropped_by_rate(), 2);
    assert_eq!(store.records().len(), 21);
    assert_eq!(
        fs::read_to_string(dir.path().join("inbox/worker.jsonl"))
            .unwrap()
            .lines()
            .count(),
        5
    );
}

#[test]
fn inbox_appends_one_line_per_transition_and_rotates() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let mut wide = sample("worker", Severity::Warning, 1);
    wide.evidence_ids = (1..=32)
        .map(|seq| format!("log:1:{seq}:{}", "9".repeat(63)))
        .collect();
    for value in 1..=100 {
        wide.value = Reading::Value(value);
        observe(&mut store, value, app(1), wide.clone());
    }
    let inbox = dir.path().join("inbox");
    let mut ids = Vec::new();
    for name in ["worker.jsonl.1", "worker.jsonl"] {
        let data = fs::read_to_string(inbox.join(name)).unwrap();
        assert!(data.ends_with('\n'));
        assert!(data.len() <= 64 * 1024);
        ids.extend(data.lines().map(|line| {
            let doc: Value = serde_json::from_str(line).unwrap();
            doc["delivery_id"].as_str().unwrap().parse::<u64>().unwrap()
        }));
    }
    assert_eq!(ids.last(), Some(&100));
    assert!(ids[0] > 1);
    assert_eq!(ids, (ids[0]..=100).collect::<Vec<_>>());
    assert_eq!(fs::read_dir(inbox).unwrap().count(), 2);
}

#[test]
fn host_items_go_to_the_host_inbox() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let key = Key {
        kind: "disk".into(),
        subject: Subject::Host("/var/data".into()),
    };
    observe(
        &mut store,
        1,
        key,
        sample("/var/data", Severity::Warning, 1),
    );
    let doc = read(&dir.path().join("inbox/_host.jsonl"));
    assert_eq!(doc["app"], "host");
    assert_eq!(doc["item"], "disk:/var/data");
}

#[test]
fn unsafe_app_names_use_the_id_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    for (id, label) in [(7, "../other"), (8, "a name"), (9, "_host"), (10, "id-7")] {
        observe(&mut store, 1, app(id), sample(label, Severity::Warning, 1));
        let doc = read(&dir.path().join(format!("inbox/id-{id}.jsonl")));
        assert_eq!(doc["app"], label);
    }
    observe(
        &mut store,
        1,
        app(11),
        sample("safe.name-1", Severity::Warning, 1),
    );
    assert!(dir.path().join("inbox/safe.name-1.jsonl").is_file());
    assert!(!dir.path().join("other.jsonl").exists());
}

#[test]
fn output_failure_does_not_fail_the_commit() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut store = Store::open(path).unwrap();
    fs::set_permissions(path.join("alerts"), fs::Permissions::from_mode(0o500)).unwrap();
    observe(
        &mut store,
        1,
        app(1),
        sample("worker", Severity::Warning, 1),
    );
    assert_eq!(store.records().len(), 1);
    assert_eq!(store.output_errors(), 1);
    assert!(!spool_path(path, 1).exists());
    assert!(path.join("items.json").is_file());
    assert!(path.join("sent.jsonl").is_file());
    assert_eq!(read(&path.join("feed.json"))["unresolved"], 1);
    assert_eq!(read(&path.join("inbox/worker.jsonl"))["delivery_id"], "1");
    fs::set_permissions(path.join("alerts"), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn reemit_after_crash_repairs_the_spool() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut store = open(path, "", 0);
    observe(
        &mut store,
        1,
        app(1),
        sample("worker", Severity::Warning, 1),
    );
    let first = fs::read(spool_path(path, 1)).unwrap();
    fs::set_permissions(path.join("alerts"), fs::Permissions::from_mode(0o500)).unwrap();
    observe(
        &mut store,
        2,
        app(1),
        sample("worker", Severity::Critical, 2),
    );
    assert!(!spool_path(path, 2).exists());
    drop(store);

    fs::set_permissions(path.join("alerts"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(path.join("feed.json")).unwrap();
    let store = open(path, "", 3);
    assert_eq!(store.output_errors(), 0);
    assert_eq!(fs::read(spool_path(path, 1)).unwrap(), first);
    assert_eq!(read(&spool_path(path, 2))["transition"], "WORSENING");
    assert_eq!(read(&path.join("feed.json"))["class"], "critical");
    assert_eq!(
        fs::read_to_string(path.join("inbox/worker.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn spool_refuses_a_directory_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(target.path(), dir.path().join("alerts")).unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    observe(
        &mut store,
        1,
        app(1),
        sample("worker", Severity::Warning, 1),
    );
    assert_eq!(store.output_errors(), 2);
    assert_eq!(fs::read_dir(target.path()).unwrap().count(), 0);
    assert_eq!(read(&dir.path().join("feed.json"))["unresolved"], 1);
}

#[test]
fn no_terminal_writes_in_source() {
    fn check(directory: &Path) {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                check(&path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let source = fs::read_to_string(&path).unwrap();
                for forbidden in ["/dev/tty", "/dev/pts", "TIOCSTI"] {
                    assert!(!source.contains(forbidden), "found {forbidden} in {path:?}");
                }
            }
        }
    }
    check(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
}
