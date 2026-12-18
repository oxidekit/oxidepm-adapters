use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use oxidepm_adapter_sentinel::delta::{Feedback, Item, Subject};
use oxidepm_adapter_sentinel_scan::config::Config;
use oxidepm_adapter_sentinel_scan::confine::Confined;
use oxidepm_adapter_sentinel_scan::repo::Scanner;

struct Fixture {
    working: tempfile::TempDir,
    state: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            working: tempfile::tempdir().unwrap(),
            state: tempfile::tempdir().unwrap(),
        };
        fixture.git(&["init", "-q"]);
        fixture
    }

    fn git(&self, args: &[&str]) {
        let result = Command::new("git")
            .current_dir(self.working.path())
            .env("HOME", self.working.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    fn scanner(&self) -> Scanner<Confined> {
        let path = self.working.path().to_str().unwrap();
        let config =
            Config::parse(&format!("[[repos]]\nlabel = 'project'\npath = {path:?}\n")).unwrap();
        Scanner::open(self.state.path(), &config, 1000).unwrap()
    }

    fn reflog(&self, path: &str, message: &str) {
        let path = self
            .working
            .path()
            .join(".git/logs/refs/remotes")
            .join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(
            log,
            "{} {} User <operator@example.invalid> 12345 +0000\t{message}",
            "0".repeat(40),
            "1".repeat(40)
        )
        .unwrap();
    }
}

fn items(scanner: &Scanner<Confined>) -> Vec<&Item> {
    scanner
        .store()
        .engine()
        .items()
        .filter_map(|(item, feedback)| (feedback != Some(Feedback::Resolved)).then_some(item))
        .collect()
}

fn only_item<'a>(scanner: &'a Scanner<Confined>, kind: &str) -> &'a Item {
    let items = items(scanner);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].key.kind, kind);
    items[0]
}

fn all_state_files(root: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    for entry in root.read_dir().unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            result.extend(all_state_files(&entry.path()));
        } else {
            result.push(entry.path());
        }
    }
    result
}

#[test]
fn the_first_scan_raises_nothing() {
    let f = Fixture::new();
    f.git(&["remote", "add", "origin", "https://example.invalid/project"]);
    f.reflog("origin/main", "update by push");
    let mut scanner = f.scanner();
    assert_eq!(scanner.scan(1000).unwrap().scanned, 1);
    assert!(items(&scanner).is_empty());
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(f.state.path().join("repos.json")).unwrap()).unwrap();
    assert!(state.to_string().contains("example.invalid/project"));
}

#[test]
fn a_new_remote_raises_one_item_without_the_url() {
    let f = Fixture::new();
    let mut scanner = f.scanner();
    scanner.scan(1000).unwrap();
    f.git(&[
        "remote",
        "add",
        "origin",
        "https://example.invalid/private-project",
    ]);
    scanner.scan(2000).unwrap();
    let item = only_item(&scanner, "repo_remote_added");
    assert_eq!(item.key.subject, Subject::Host("project/origin".into()));
    assert_eq!(item.sample.value.numeric(), Some(1));
    assert!(!serde_json::to_string(item)
        .unwrap()
        .contains("example.invalid"));
}

#[test]
fn a_changed_remote_url_is_detected_and_credentials_never_appear_anywhere() {
    let f = Fixture::new();
    f.git(&[
        "remote",
        "add",
        "origin",
        "https://fixture-user:fixture-secret@example.invalid/project?fixture-query",
    ]);
    let mut scanner = f.scanner();
    scanner.scan(1000).unwrap();
    f.git(&[
        "remote",
        "set-url",
        "origin",
        "https://fixture-user:fixture-updated@example.invalid/project?fixture-query",
    ]);
    scanner.scan(2000).unwrap();
    only_item(&scanner, "repo_remote_changed");

    for path in all_state_files(f.state.path()) {
        let text = fs::read_to_string(&path).unwrap();
        for marker in [
            "fixture-user",
            "fixture-secret",
            "fixture-updated",
            "fixture-query",
            "https://",
        ] {
            assert!(!text.contains(marker), "unexpected text in {path:?}");
        }
        if path.file_name().unwrap() != "repos.json" {
            assert!(!text.contains("example.invalid"), "{path:?}");
        }
    }
}

#[test]
fn a_removed_remote() {
    let f = Fixture::new();
    f.git(&[
        "remote",
        "add",
        "origin",
        "git@example.invalid:owner/project",
    ]);
    let mut scanner = f.scanner();
    scanner.scan(1000).unwrap();
    f.git(&["remote", "remove", "origin"]);
    scanner.scan(2000).unwrap();
    only_item(&scanner, "repo_remote_removed");
}

#[test]
fn a_push_reflog_line_raises_a_push_item() {
    let f = Fixture::new();
    f.git(&["remote", "add", "origin", "https://example.invalid/project"]);
    f.git(&["commit", "--allow-empty", "-qm", "Fixture"]);
    f.git(&[
        "update-ref",
        "--create-reflog",
        "-m",
        "fetch",
        "refs/remotes/origin/main",
        "HEAD",
    ]);
    let mut first = f.scanner();
    first.scan(1000).unwrap();
    drop(first);
    f.reflog("origin/main", "update by push: example");
    f.reflog("origin/main", "fetch");
    f.reflog("origin/main", "update by push");
    let mut scanner = f.scanner();
    scanner.scan(2000).unwrap();
    let item = only_item(&scanner, "repo_push");
    assert_eq!(item.sample.value.numeric(), Some(2));
    assert_eq!(
        item.sample.evidence_ids,
        ["scan:project:origin:2", "scan:project:origin:4"]
    );
    scanner.scan(3000).unwrap();
    assert_eq!(scanner.store().records().len(), 1);
}

#[test]
fn a_linked_worktree_uses_the_configured_common_git_directory() {
    let f = Fixture::new();
    let linked = tempfile::tempdir().unwrap();
    let checkout = linked.path().join("linked");
    f.git(&["commit", "--allow-empty", "-qm", "Fixture"]);
    f.git(&[
        "worktree",
        "add",
        "-qb",
        "fixture-linked",
        checkout.to_str().unwrap(),
    ]);
    let root = f.working.path().to_str().unwrap();
    let checkout = checkout.to_str().unwrap();
    let config = Config::parse(&format!(
        "[[repos]]\nlabel = 'project'\npath = {root:?}\n[[repos]]\nlabel = 'linked'\npath = {checkout:?}\n"
    )).unwrap();
    let mut scanner = Scanner::open(f.state.path(), &config, 1000).unwrap();
    assert_eq!(scanner.scan(1000).unwrap().scanned, 2);
    f.git(&["remote", "add", "origin", "https://example.invalid/project"]);
    scanner.scan(2000).unwrap();
    let observed: Vec<_> = items(&scanner)
        .into_iter()
        .map(|item| &item.key.subject)
        .collect();
    assert_eq!(
        observed,
        [
            &Subject::Host("linked/origin".into()),
            &Subject::Host("project/origin".into())
        ]
    );
}

#[test]
fn a_clean_repo_raises_nothing() {
    let f = Fixture::new();
    let mut scanner = f.scanner();
    assert_eq!(scanner.scan(1000).unwrap().scanned, 1);
    assert_eq!(scanner.scan(2000).unwrap().scanned, 1);
    assert!(scanner.store().records().is_empty());
}

#[test]
fn remote_names_are_sanitised() {
    let f = Fixture::new();
    let mut scanner = f.scanner();
    scanner.scan(1000).unwrap();
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(f.working.path().join(".git/config"))
        .unwrap();
    writeln!(
        config,
        "[remote \"name with spaces\"]\n  url = https://example.invalid/project"
    )
    .unwrap();
    scanner.scan(2000).unwrap();
    let item = only_item(&scanner, "repo_remote_added");
    assert_eq!(item.key.subject, Subject::Host("project/remote-1".into()));
    assert!(!serde_json::to_string(item)
        .unwrap()
        .contains("name with spaces"));
}

#[test]
fn the_item_clears_when_the_remote_list_matches_again() {
    let f = Fixture::new();
    let mut scanner = f.scanner();
    scanner.scan(1000).unwrap();
    f.git(&["remote", "add", "origin", "https://example.invalid/project"]);
    scanner.scan(2000).unwrap();
    only_item(&scanner, "repo_remote_added");
    f.git(&["remote", "remove", "origin"]);
    scanner.scan(3000).unwrap();
    assert!(items(&scanner).is_empty());
    assert_eq!(scanner.store().records().len(), 2);
}

#[test]
fn a_busy_reflog_reports_its_gap_while_another_repository_reports_pushes() {
    let busy = Fixture::new();
    let healthy = Fixture::new();
    for fixture in [&busy, &healthy] {
        fixture.git(&["remote", "add", "origin", "https://example.invalid/project"]);
        fixture.reflog("origin/main", "fetch");
    }
    let config = Config::parse(&format!(
        "[[repos]]\nlabel = 'busy'\npath = {:?}\n[[repos]]\nlabel = 'healthy'\npath = {:?}\n",
        busy.working.path().to_str().unwrap(),
        healthy.working.path().to_str().unwrap()
    ))
    .unwrap();
    let mut scanner = Scanner::open(busy.state.path(), &config, 1000).unwrap();
    let baseline = serde_json::to_value(scanner.scan(1000).unwrap()).unwrap();
    assert!(items(&scanner).is_empty());

    let message = format!("update by push: {}", "x".repeat(1024));
    for _ in 0..256 {
        busy.reflog("origin/main", &message);
    }
    healthy.reflog("origin/main", "update by push");
    let report = serde_json::to_value(scanner.scan(2000).unwrap()).unwrap();
    assert_eq!(report["scanned"], 2);
    assert_eq!(
        report["reflog_gaps"],
        serde_json::json!({"busy": "saved reflog position unavailable"})
    );
    assert_eq!(baseline["reflog_gaps"], serde_json::json!({}));
    let found = items(&scanner);
    let healthy_push = found
        .iter()
        .find(|item| {
            item.key.kind == "repo_push"
                && item.key.subject == Subject::Host("healthy/origin".into())
        })
        .expect("healthy push item");
    assert_eq!(healthy_push.sample.value.numeric(), Some(1));
    assert!(found.iter().any(|item| {
        item.key.kind == "repo_push" && item.key.subject == Subject::Host("busy/origin".into())
    }));
    assert!(found.iter().any(|item| {
        item.key.kind == "repo_reflog_gap" && item.key.subject == Subject::Host("busy".into())
    }));
}

#[test]
fn a_partial_push_is_counted_once_after_it_completes() {
    let fixture = Fixture::new();
    fixture.git(&["remote", "add", "origin", "https://example.invalid/project"]);
    fixture.reflog("origin/main", "fetch");
    let mut scanner = fixture.scanner();
    let baseline = serde_json::to_value(scanner.scan(1000).unwrap()).unwrap();
    assert_eq!(baseline["reflog_gaps"], serde_json::json!({}));

    let path = fixture
        .working
        .path()
        .join(".git/logs/refs/remotes/origin/main");
    let mut log = fs::OpenOptions::new().append(true).open(path).unwrap();
    write!(
        log,
        "{} {} Fixture <fixture@example.invalid> 12345 +0000\tupdate by push",
        "0".repeat(40),
        "1".repeat(40)
    )
    .unwrap();
    let incomplete = serde_json::to_value(scanner.scan(2000).unwrap()).unwrap();
    assert_eq!(incomplete["reflog_gaps"], serde_json::json!({}));
    assert!(items(&scanner).is_empty());

    writeln!(log).unwrap();
    drop(scanner);
    let mut scanner = fixture.scanner();
    let complete = serde_json::to_value(scanner.scan(3000).unwrap()).unwrap();
    assert_eq!(complete["reflog_gaps"], serde_json::json!({}));
    let item = only_item(&scanner, "repo_push");
    assert_eq!(item.sample.value.numeric(), Some(1));
    assert_eq!(item.sample.evidence_ids, ["scan:project:origin:2"]);
    drop(scanner);

    let mut scanner = fixture.scanner();
    scanner.scan(4000).unwrap();
    assert_eq!(scanner.store().records().len(), 1);
    assert_eq!(only_item(&scanner, "repo_push").last_seen, 3000);
}

#[test]
fn a_saved_record_at_the_tail_boundary_keeps_push_coverage() {
    let fixture = Fixture::new();
    fixture.git(&["remote", "add", "origin", "https://example.invalid/project"]);
    fixture.reflog("origin/main", "fetch");
    fixture.reflog("origin/main", "fetch after a branch changed");
    let path = fixture
        .working
        .path()
        .join(".git/logs/refs/remotes/origin/main");
    let bytes = fs::read(&path).unwrap();
    let anchor_len = bytes
        .split_inclusive(|&byte| byte == b'\n')
        .next_back()
        .unwrap()
        .len();
    let mut scanner = fixture.scanner();
    scanner.scan(1000).unwrap();

    let prefix = format!(
        "{} {} Fixture <fixture@example.invalid> 12345 +0000\tupdate by push: ",
        "0".repeat(40),
        "1".repeat(40)
    );
    let mut log = fs::OpenOptions::new().append(true).open(path).unwrap();
    let padding = "x".repeat(256 * 1024 - anchor_len - prefix.len() - 1);
    writeln!(log, "{prefix}{padding}").unwrap();
    let report = serde_json::to_value(scanner.scan(2000).unwrap()).unwrap();

    let item = only_item(&scanner, "repo_push");
    assert_eq!(item.sample.value.numeric(), Some(1));
    assert_eq!(item.sample.evidence_ids, ["scan:project:origin:3"]);
    assert_eq!(report["reflog_gaps"], serde_json::json!({}));
}

#[test]
fn a_failed_scan_commit_keeps_the_saved_reflog_position() {
    let fixture = Fixture::new();
    fixture.git(&["remote", "add", "origin", "https://example.invalid/project"]);
    fixture.reflog("origin/main", "fetch");
    let mut scanner = fixture.scanner();
    scanner.scan(1000).unwrap();

    let state = fixture.state.path();
    let before = fs::read(state.join("repos.json")).unwrap();
    let log = fixture
        .working
        .path()
        .join(".git/logs/refs/remotes/origin/main");
    fs::write(
        log,
        format!(
            "{} {} Fixture <fixture@example.invalid> 12346 +0000\tfetch after rotation\n",
            "0".repeat(40),
            "1".repeat(40)
        ),
    )
    .unwrap();

    let staging = state.join(".scanned.json.tmp");
    fs::create_dir(&staging).unwrap();
    assert!(scanner.scan(2000).is_err());
    assert!(
        fs::read(state.join("repos.json")).unwrap() == before,
        "a failed scan changed the saved reflog position"
    );
    fs::remove_dir(staging).unwrap();

    let recovered = serde_json::to_value(scanner.scan(3000).unwrap()).unwrap();
    assert_eq!(
        recovered["reflog_gaps"],
        serde_json::json!({"project": "saved reflog position unavailable"})
    );
    let gap = only_item(&scanner, "repo_reflog_gap");
    assert_eq!(gap.key.subject, Subject::Host("project".into()));
}

#[test]
fn a_repository_missing_at_startup_can_be_baselined_in_the_same_scanner() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let healthy = Fixture::new();
    let late = Fixture::new();
    late.git(&[
        "remote",
        "add",
        "origin",
        "https://example.invalid/original",
    ]);
    let parent = tempfile::tempdir().unwrap();
    let delayed = parent.path().join("late");
    let config = Config::parse(&format!(
        "[[repos]]\nlabel = 'healthy'\npath = {:?}\n[[repos]]\nlabel = 'late'\npath = {:?}\n",
        healthy.working.path().to_str().unwrap(),
        delayed.to_str().unwrap()
    ))
    .unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&attempts);
    let watched = delayed.clone();
    let mut scanner = Scanner::open_with(healthy.state.path(), &config, 1000, move |path| {
        if path == watched {
            count.fetch_add(1, Ordering::Relaxed);
        }
        Confined::open(path)
    })
    .unwrap();

    let first = scanner.scan(1000).unwrap();
    assert_eq!(first.scanned, 1);
    assert_eq!(first.refused, ["late"]);
    assert_eq!(first.diff["late"].not_checked, Some("not found"));

    fs::rename(late.working.path(), &delayed).unwrap();
    let baseline = scanner.scan(2000).unwrap();
    assert_eq!(baseline.scanned, 2);
    assert!(baseline.refused.is_empty());
    assert!(items(&scanner).is_empty());

    fs::write(
        delayed.join(".git/config"),
        "[remote \"origin\"]\nurl = https://example.invalid/changed\n",
    )
    .unwrap();
    assert_eq!(scanner.scan(3000).unwrap().scanned, 2);
    let item = only_item(&scanner, "repo_remote_changed");
    assert_eq!(item.key.subject, Subject::Host("late/origin".into()));
    assert_eq!(item.sample.value.numeric(), Some(1));
    assert_eq!(attempts.load(Ordering::Relaxed), 3);
}

#[test]
fn an_initial_permission_denial_stays_explicit() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let fixture = Fixture::new();
    let path = fixture.working.path().to_str().unwrap();
    let config = Config::parse(&format!("[[repos]]\nlabel = 'denied'\npath = {path:?}\n")).unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&attempts);
    let mut scanner =
        Scanner::<Confined>::open_with(fixture.state.path(), &config, 1000, move |_| {
            count.fetch_add(1, Ordering::Relaxed);
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .unwrap();
    for time in [1000, 2000] {
        let report = scanner.scan(time).unwrap();
        assert_eq!(report.scanned, 0);
        assert_eq!(report.refused, ["denied"]);
        assert_eq!(report.diff["denied"].not_checked, Some("permission denied"));
    }
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}

#[test]
fn legacy_dot_syntax_remote_sections_are_detected() {
    let f = Fixture::new();
    let mut scanner = f.scanner();
    scanner.scan(1000).unwrap();
    let config_path = f.working.path().join(".git/config");
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(&config_path)
        .unwrap();
    writeln!(
        config,
        "[remote.Evil]\n\turl = https://example.invalid/evil"
    )
    .unwrap();
    drop(config);

    scanner.scan(2000).unwrap();
    let item = only_item(&scanner, "repo_remote_added");
    assert_eq!(item.key.subject, Subject::Host("project/evil".into()));

    let base = Fixture::new();
    let mut base_config = fs::OpenOptions::new()
        .append(true)
        .open(base.working.path().join(".git/config"))
        .unwrap();
    writeln!(
        base_config,
        "[remote.origin]\n\turl = https://example.invalid/original"
    )
    .unwrap();
    drop(base_config);
    let mut scanner = base.scanner();
    scanner.scan(1000).unwrap();
    assert!(items(&scanner).is_empty());

    let text = fs::read_to_string(base.working.path().join(".git/config")).unwrap();
    fs::write(
        base.working.path().join(".git/config"),
        text.replace("/original", "/changed"),
    )
    .unwrap();
    scanner.scan(2000).unwrap();
    let changed = only_item(&scanner, "repo_remote_changed");
    assert_eq!(changed.key.subject, Subject::Host("project/origin".into()));
}

#[test]
fn reflog_gap_scans_visible_tail_for_pushes_and_keeps_durable_gap_item() {
    let f = Fixture::new();
    f.git(&["remote", "add", "origin", "https://example.invalid/project"]);
    f.reflog("origin/main", "fetch");
    let mut scanner = f.scanner();
    scanner.scan(1000).unwrap();
    assert!(items(&scanner).is_empty());

    let filler = format!("fetch: {}", "x".repeat(1024));
    for _ in 0..260 {
        f.reflog("origin/main", &filler);
    }
    f.reflog("origin/main", "update by push: after gap");
    let report = serde_json::to_value(scanner.scan(2000).unwrap()).unwrap();
    assert_eq!(
        report["reflog_gaps"],
        serde_json::json!({"project": "saved reflog position unavailable"})
    );
    let current = items(&scanner);
    assert!(
        current.iter().any(|item| item.key.kind == "repo_push"),
        "expected visible tail push to be reported: {current:?}"
    );
    assert!(
        current.iter().any(|item| {
            item.key.kind == "repo_reflog_gap"
                && item.key.subject == Subject::Host("project".into())
                && item.sample.severity == oxidepm_adapter_sentinel::delta::Severity::Warning
        }),
        "expected durable repo_reflog_gap warning item: {current:?}"
    );

    // Next clean scan must NOT erase the durable gap item.
    let next = serde_json::to_value(scanner.scan(3000).unwrap()).unwrap();
    assert_eq!(next["reflog_gaps"], serde_json::json!({}));
    assert!(
        items(&scanner)
            .iter()
            .any(|item| item.key.kind == "repo_reflog_gap"),
        "gap item was erased on the next scan"
    );
}

#[test]
fn replaced_repository_directory_recovers_on_next_scan() {
    let parent = tempfile::tempdir().unwrap();
    let repo_dir = parent.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    let init = |dir: &Path| {
        let status = Command::new("git")
            .current_dir(dir)
            .env("HOME", dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(status.success());
    };
    init(&repo_dir);

    let state = tempfile::tempdir().unwrap();
    let config = Config::parse(&format!(
        "[[repos]]\nlabel = 'project'\npath = {:?}\n",
        repo_dir.to_str().unwrap()
    ))
    .unwrap();
    let mut scanner = Scanner::open(state.path(), &config, 1000).unwrap();
    let first = scanner.scan(1000).unwrap();
    assert_eq!(first.scanned, 1);
    assert!(first.refused.is_empty());

    // Replace the repository directory with a new inode at the same path.
    let moved = parent.path().join("old-repo");
    fs::rename(&repo_dir, &moved).unwrap();
    fs::remove_dir_all(&moved).unwrap();
    fs::create_dir(&repo_dir).unwrap();
    init(&repo_dir);

    let second = scanner.scan(2000).unwrap();
    assert_eq!(second.scanned, 1, "refused={:?}", second.refused);
    assert!(second.refused.is_empty());
}
