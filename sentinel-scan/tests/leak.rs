mod support;

use std::fs;
use std::path::Path;

use oxidepm_adapter_sentinel::canary::Registry;
use oxidepm_adapter_sentinel::delta::{Item, Severity, Subject};
use oxidepm_adapter_sentinel_scan::confine::Confined;
use oxidepm_adapter_sentinel_scan::repo::{ScanReport, Scanner};
use serde_json::Value;
use support::{commit, Fixture};

fn items(scanner: &Scanner<Confined>) -> Vec<&Item> {
    scanner
        .store()
        .engine()
        .items()
        .map(|(item, _)| item)
        .collect()
}

fn diff(report: ScanReport) -> Value {
    serde_json::to_value(report).unwrap()["diff"]["project"].clone()
}

fn header() -> String {
    ["-----", "BEGIN ", "PRIVATE", " KEY", "-----"].concat()
}

fn assert_absent(dir: &Path, values: &[&str]) {
    for entry in dir.read_dir().unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            assert_absent(&path, values);
        } else {
            let bytes = fs::read(&path).unwrap();
            for value in values {
                assert!(
                    !bytes
                        .windows(value.len())
                        .any(|window| window == value.as_bytes()),
                    "unexpected source in {}",
                    path.file_name().unwrap().display()
                );
            }
        }
    }
}

#[test]
fn a_diff_with_a_key_shape_raises_one_item_without_the_value() {
    let fixture = Fixture::new();
    let secret = header();
    let payload = "unrelated fixture content";
    commit(
        &fixture,
        "fixture.txt",
        format!("context\n{secret} {payload}\n"),
    );
    let mut scanner = fixture.scanner("");
    let result = diff(scanner.scan(1_000).unwrap());
    assert_eq!(result["commits_scanned"], 1);
    let items = items(&scanner);
    assert_eq!(items.len(), 1);
    let item = items[0];
    assert_eq!(item.key.kind, "leak:private_key");
    assert_eq!(item.key.subject, Subject::Host("project".into()));
    assert_eq!(item.sample.severity, Severity::Critical);
    assert_eq!(item.sample.value.numeric(), Some(1));
    assert_eq!(item.sample.detail.as_deref(), Some("fixture.txt:2"));
    assert!(item.sample.evidence_ids[0].starts_with("diff:project:"));
    assert!(item.sample.evidence_ids[0].ends_with(":2"));
    assert_absent(fixture.state.path(), &[&secret, payload]);
}

#[test]
fn a_clean_diff_raises_none() {
    let fixture = Fixture::new();
    commit(&fixture, "fixture.txt", "ordinary content\n");
    let mut scanner = fixture.scanner("");
    assert_eq!(diff(scanner.scan(1_000).unwrap())["commits_scanned"], 1);
    assert!(items(&scanner).is_empty());
}

#[test]
fn removed_lines_are_not_flagged() {
    let fixture = Fixture::new();
    commit(
        &fixture,
        "fixture.txt",
        format!("{}\nunchanged\n", header()),
    );
    let mut scanner = fixture.scanner("");
    scanner.scan(1_000).unwrap();
    let records = scanner.store().records().len();
    let evidence = items(&scanner)[0].sample.evidence_ids.clone();
    commit(&fixture, "fixture.txt", "unchanged\n");
    assert_eq!(diff(scanner.scan(2_000).unwrap())["commits_scanned"], 1);
    assert_eq!(scanner.store().records().len(), records);
    assert_eq!(items(&scanner)[0].sample.evidence_ids, evidence);
    assert_eq!(items(&scanner)[0].last_seen, 1_000);
}

#[test]
fn markers_match_case_options_and_never_print() {
    for insensitive in [false, true] {
        let fixture = Fixture::new();
        commit(
            &fixture,
            "cobalt+signal.txt",
            "cobalt+signal\nCOBALT+SIGNAL\ncobalttsignal\n",
        );
        let mut scanner = fixture.scanner(&format!(
            "[leak]\nmarkers = ['cobalt+signal']\nmarker_case_insensitive = {insensitive}"
        ));
        scanner.scan(1_000).unwrap();
        let items = items(&scanner);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key.kind, "leak:marker");
        assert_eq!(
            items[0].sample.value.numeric(),
            Some(1 + u64::from(insensitive))
        );
        assert_absent(fixture.state.path(), &["cobalt+signal", "COBALT+SIGNAL"]);
    }
}

#[test]
fn binary_and_oversize_blobs_are_skipped_and_counted() {
    let fixture = Fixture::new();
    commit(&fixture, "binary", format!("\0{}\n", header()));
    commit(
        &fixture,
        "large",
        format!("{}\n{}", header(), "x".repeat(513)),
    );
    let mut scanner = fixture.scanner("[leak]\nmax_blob_bytes = 512");
    let report = diff(scanner.scan(1_000).unwrap());
    assert_eq!(report["skipped_blobs"], 2);
    assert_eq!(report["commits_scanned"], 2);
    assert!(items(&scanner).is_empty());
}

#[test]
fn each_commit_is_scanned_once_across_restarts() {
    let fixture = Fixture::new();
    for line in ["one\n", "two\n", "three\n"] {
        commit(&fixture, "fixture.txt", line);
    }
    let settings = "[leak]\nmax_commits_per_pass = 1";
    for time in [1_000, 2_000, 3_000, 4_000] {
        let mut scanner = fixture.scanner(settings);
        let report = diff(scanner.scan(time).unwrap());
        assert_eq!(report["commits_scanned"], u32::from(time < 4_000));
        assert_eq!(report["commits_left"].as_u64().unwrap() > 0, time < 3_000);
    }
    assert!(fixture.state.path().join("scanned.json").is_file());
}

#[test]
fn a_canary_token_in_a_commit_is_critical_and_named() {
    let fixture = Fixture::new();
    let mut registry = Registry::load(fixture.state.path()).unwrap();
    let token = registry
        .create(fixture.state.path(), "fixture".into(), 1_000)
        .unwrap();
    commit(&fixture, "fixture.txt", &token);
    let mut scanner = fixture.scanner("");
    scanner.scan(2_000).unwrap();
    let items = items(&scanner);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].key.kind, "canary_commit:fixture");
    assert_eq!(items[0].sample.severity, Severity::Critical);
    assert_absent(fixture.state.path(), &[&token]);
}

#[test]
fn an_unknown_canary_token_is_a_warning() {
    let fixture = Fixture::new();
    let token = ["oxd_", "canary_", &"ab".repeat(16)].concat();
    commit(&fixture, "fixture.txt", &token);
    let mut scanner = fixture.scanner("");
    scanner.scan(1_000).unwrap();
    let items = items(&scanner);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].key.kind, "canary_unknown");
    assert_eq!(items[0].sample.severity, Severity::Warning);
    assert_absent(fixture.state.path(), &[&token]);
}

#[test]
fn merge_and_root_commits_are_handled() {
    let fixture = Fixture::new();
    commit(&fixture, "root.txt", format!("{}\n", header()));
    fixture.git(&["checkout", "-qb", "topic"]);
    commit(&fixture, "topic.txt", format!("{}\n", header()));
    fixture.git(&["checkout", "-q", "main"]);
    commit(&fixture, "other.txt", "ordinary content\n");
    fixture.git(&["merge", "--no-ff", "-qm", "Merge", "topic"]);
    fixture.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    fixture.git(&["pack-refs", "--all"]);
    fixture.git(&["gc", "--quiet"]);
    let mut scanner = fixture.scanner("");
    assert_eq!(diff(scanner.scan(1_000).unwrap())["commits_scanned"], 4);
    let items = items(&scanner);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].sample.value.numeric(), Some(3));
}

#[test]
fn a_corrupt_object_is_reported_not_checked_and_the_pass_continues() {
    let fixture = Fixture::new();
    commit(&fixture, "bad.txt", "ordinary content\n");
    let oid = fixture.git(&["rev-parse", "HEAD:bad.txt"]);
    let oid = std::str::from_utf8(&oid.stdout).unwrap().trim();
    fixture.git(&["update-ref", "refs/remotes/origin/damaged", "HEAD"]);
    fixture.git(&["checkout", "-q", "--orphan", "fresh"]);
    fixture.git(&["rm", "-qf", "--", "bad.txt"]);
    commit(&fixture, "good.txt", format!("{}\n", header()));
    let object = fixture
        .root
        .path()
        .join(".git/objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    fs::remove_file(&object).unwrap();
    fs::write(object, b"unreadable object").unwrap();
    let mut scanner = fixture.scanner("");
    let report = diff(scanner.scan(1_000).unwrap());
    assert_eq!(report["not_checked"], "invalid data");
    assert_eq!(report["commits_scanned"], 1);
    assert_eq!(
        items(&scanner)[0].sample.detail.as_deref(),
        Some("good.txt:1")
    );
    assert_eq!(diff(scanner.scan(2_000).unwrap())["commits_scanned"], 0);
}

#[test]
fn a_byte_budget_truncates_without_recording_incomplete_commits() {
    let fixture = Fixture::new();
    commit(
        &fixture,
        "fixture.txt",
        format!("{}\n{}", header(), "x".repeat(4_096)),
    );
    let mut scanner = fixture.scanner("[leak]\nmax_bytes_per_pass = 100");
    let report = diff(scanner.scan(1_000).unwrap());
    assert_eq!(report["commits_scanned"], 0);
    assert_eq!(report["commits_left"], 1);
    assert_eq!(items(&scanner)[0].key.kind, "scan_truncated");
    drop(scanner);
    let mut scanner = fixture.scanner("");
    assert_eq!(diff(scanner.scan(2_000).unwrap())["commits_scanned"], 1);
}

#[test]
fn the_pass_stops_at_its_deadline_and_reports_truncation() {
    use std::fs::File;
    use std::io;
    use std::time::Duration;

    use oxidepm_adapter_sentinel_scan::confine::Opener;

    struct Delayed(Confined);

    impl Opener for Delayed {
        fn root(&self) -> &Path {
            self.0.root()
        }

        fn open_dir(&self, relative: &Path) -> io::Result<File> {
            self.0.open_dir(relative)
        }

        fn open_file(&self, relative: &Path) -> io::Result<File> {
            if relative.starts_with(".git/objects") {
                std::thread::sleep(Duration::from_millis(40));
            }
            self.0.open_file(relative)
        }
    }

    let fixture = Fixture::new();
    commit(&fixture, "fixture.txt", format!("{}\n", header()));
    let config = fixture.config("[leak]\ndeadline_ms = 10");
    let mut scanner = Scanner::open_with(fixture.state.path(), &config, 1_000, |path| {
        Confined::open(path).map(Delayed)
    })
    .unwrap();
    let report = diff(scanner.scan(1_000).unwrap());
    assert_eq!(report["commits_scanned"], 0);
    assert_eq!(report["commits_left"], 1);
    let (item, _) = scanner.store().engine().items().next().unwrap();
    assert_eq!(item.key.kind, "scan_truncated");
    assert_eq!(item.sample.severity, Severity::Warning);
    assert_eq!(
        item.sample.detail.as_deref(),
        Some("window truncated: 1 commits left")
    );
    drop(scanner);
    let mut scanner = fixture.scanner("");
    assert_eq!(diff(scanner.scan(2_000).unwrap())["commits_scanned"], 1);
}
