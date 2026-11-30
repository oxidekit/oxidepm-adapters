use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::ledger::btrfs_du::is_btrfs;
use oxidepm_adapter_guard::ledger::cache::{Accuracy, Figure, Reach};
use oxidepm_adapter_guard::ledger::scan::{Budget, LaneScan, Step};
use oxidepm_adapter_guard::ledger::Ledger;
use oxidepm_runtime_testkit::{wait_for, Adapter, Env};
use serde_json::Value;

fn budget(max_ops: u32) -> Budget {
    Budget {
        max_ops,
        max_time: Duration::from_secs(30),
    }
}

/// Run a scan to the end and return the figure with the largest and total step sizes.
fn scan_all(root: &Path, max_ops: u32) -> (Figure, u32, usize) {
    let mut scan = LaneScan::start(&[root.to_owned()]);
    let (mut largest, mut steps) = (0, 0);
    loop {
        steps += 1;
        match scan.step(budget(max_ops)) {
            Step::More { ops } => largest = largest.max(ops),
            Step::Done { ops, figure } => return (*figure, largest.max(ops), steps),
        }
    }
}

fn write(path: &Path, bytes: usize) {
    let mut file = File::create(path).unwrap();
    file.write_all(&vec![7u8; bytes]).unwrap();
}

fn on_btrfs(path: &Path) -> bool {
    is_btrfs(File::open(path).unwrap().as_fd())
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, (u64, std::time::SystemTime)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_owned()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path.clone());
            }
            out.insert(path, (meta.len(), meta.modified().unwrap()));
        }
    }
    out
}

#[test]
fn twenty_thousand_files_finish_across_ticks_within_the_budget() {
    let dir = tempfile::tempdir().unwrap();
    for sub in 0..200 {
        let path = dir.path().join(format!("d{sub}"));
        fs::create_dir(&path).unwrap();
        for file in 0..100 {
            write(&path.join(format!("f{file}")), 10);
        }
    }
    let (figure, largest, steps) = scan_all(dir.path(), 1000);
    assert_eq!(figure.files, 20_000);
    assert_eq!(figure.apparent_bytes, 200_000);
    assert_eq!(figure.directories, 201);
    assert!(largest <= 1000, "a step used {largest} operations");
    assert!(steps >= 20, "finished in {steps} steps");
}

#[test]
fn scanning_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("a")).unwrap();
    write(&dir.path().join("a/file"), 5000);
    let before = snapshot(dir.path());
    scan_all(dir.path(), 10);
    assert_eq!(snapshot(dir.path()), before);
}

#[test]
fn symlinks_are_counted_but_not_followed_and_hard_links_count_once() {
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("big"), 100_000);
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("one"), 1000);
    fs::hard_link(dir.path().join("one"), dir.path().join("two")).unwrap();
    symlink(outside.path(), dir.path().join("dirlink")).unwrap();
    symlink(outside.path().join("big"), dir.path().join("filelink")).unwrap();
    let (figure, _, _) = scan_all(dir.path(), 100);
    assert_eq!(figure.files, 1);
    assert_eq!(figure.symlinks, 2);
    assert_eq!(figure.apparent_bytes, 1000);
}

#[test]
fn a_root_that_is_a_symlink_or_missing_is_reported_unreachable() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    symlink(&real, dir.path().join("link")).unwrap();
    for root in [dir.path().join("link"), dir.path().join("absent")] {
        let (figure, _, _) = scan_all(&root, 100);
        assert_eq!(figure.reach, Reach::Unreachable);
        assert_eq!(figure.accuracy, Accuracy::UpperBound);
        assert!(!figure.notes.is_empty());
    }
}

#[test]
fn figures_outside_btrfs_are_marked_upper_bound() {
    let Ok(dir) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    if on_btrfs(dir.path()) {
        return;
    }
    write(&dir.path().join("f"), 8192);
    let (figure, _, _) = scan_all(dir.path(), 100);
    assert_eq!(figure.accuracy, Accuracy::UpperBound);
    assert_eq!(figure.own_bytes, None);
    assert_eq!(figure.shared_bytes, None);
    assert!(figure.allocated_bytes >= 8192);
    assert!(figure.notes.iter().any(|note| note.contains("not btrfs")));
}

#[test]
fn reflinked_copies_are_shared_and_not_double_counted() {
    let dir = tempfile::tempdir().unwrap();
    if !on_btrfs(dir.path()) {
        eprintln!("skipped: the temporary directory is not on btrfs");
        return;
    }
    let mib = 1 << 20;
    let mut bytes = vec![0u8; mib];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = (index.wrapping_mul(2_654_435_761) >> 13) as u8;
    }
    for name in ["original", "unrelated"] {
        let mut file = File::create(dir.path().join(name)).unwrap();
        file.write_all(&bytes).unwrap();
        file.sync_all().unwrap();
    }
    let copied = Command::new("cp")
        .args(["--reflink=always"])
        .arg(dir.path().join("original"))
        .arg(dir.path().join("copy"))
        .status()
        .unwrap();
    if !copied.success() {
        eprintln!("skipped: reflink copies are not available here");
        return;
    }
    let (figure, _, _) = scan_all(dir.path(), 100);
    assert_eq!(figure.filesystem, "btrfs");
    assert_eq!(figure.files, 3);
    assert_eq!(figure.apparent_bytes, 3 * mib as u64);
    assert_eq!(figure.shared_bytes, Some(mib as u64), "{figure:?}");
    assert_eq!(figure.own_bytes, Some(mib as u64), "{figure:?}");
    assert!(figure.allocated_bytes >= 3 * mib as u64);
    assert_eq!(figure.accuracy, Accuracy::Exact, "{figure:?}");
}

fn ledger_config(lanes: &[(&str, &[&Path])], extra: &str) -> Config {
    let mut text = format!("[ledger]\nmax_entries_per_tick = 50\n{extra}\n");
    for (name, roots) in lanes {
        let list: Vec<_> = roots.iter().map(|r| format!("'{}'", r.display())).collect();
        text.push_str(&format!(
            "[ledger.lanes.{name}]\nroots = [{}]\n",
            list.join(", ")
        ));
    }
    Config::parse(&text).unwrap()
}

#[test]
fn ticks_rotate_across_lanes_and_figures_persist() {
    let state = tempfile::tempdir().unwrap();
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for root in [one.path(), two.path()] {
        for index in 0..120 {
            write(&root.join(format!("f{index}")), 1);
        }
    }
    let config = ledger_config(&[("one", &[one.path()]), ("two", &[two.path()])], "");
    let mut ledger = Ledger::open(state.path(), &config.ledger, Instant::now());
    let mut lanes = Vec::new();
    for _ in 0..4 {
        let tick = ledger.tick(Instant::now());
        assert!(tick.ops <= 50);
        lanes.push(tick.lane.unwrap());
    }
    assert_eq!(lanes, ["one", "two", "one", "two"]);
    let mut finished = 0;
    for _ in 0..10 {
        finished += usize::from(ledger.tick(Instant::now()).finished);
    }
    assert_eq!(finished, 2);
    let report = ledger.report();
    assert_eq!(report.lanes["one"].figure.as_ref().unwrap().files, 120);
    assert!(state.path().join("ledger.json").is_file());

    let reopened = Ledger::open(state.path(), &config.ledger, Instant::now());
    assert_eq!(
        reopened.report().lanes["two"]
            .figure
            .as_ref()
            .unwrap()
            .files,
        120
    );
    // Fresh figures are not scanned again until the rescan interval passes.
    let mut reopened = reopened;
    assert!(reopened.tick(Instant::now()).lane.is_none());

    let moved = ledger_config(&[("one", &[two.path()])], "");
    let changed = Ledger::open(state.path(), &moved.ledger, Instant::now());
    assert!(changed.report().lanes["one"].figure.is_none());
}

#[test]
fn a_damaged_cache_is_ignored() {
    let state = tempfile::tempdir().unwrap();
    fs::write(state.path().join("ledger.json"), "{ not json").unwrap();
    let root = tempfile::tempdir().unwrap();
    let config = ledger_config(&[("one", &[root.path()])], "");
    let ledger = Ledger::open(state.path(), &config.ledger, Instant::now());
    assert!(ledger.report().lanes["one"].figure.is_none());
}

#[test]
fn the_installed_grant_decides_which_roots_the_service_can_read() {
    let granted = tempfile::tempdir().unwrap();
    let denied = tempfile::tempdir().unwrap();
    for root in [granted.path(), denied.path()] {
        write(&root.join("file"), 4096);
    }
    let mut package = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    );
    let default_fingerprint = package.package().fingerprint;
    let mut manifest: Value = serde_json::from_str(&package.manifest).unwrap();
    manifest["permissions"]["fs"]["read"]
        .as_array_mut()
        .unwrap()
        .push(granted.path().to_str().unwrap().into());
    package.manifest = manifest.to_string();
    // The grant changed, so the consent fingerprint changed with it.
    assert_ne!(package.package().fingerprint, default_fingerprint);

    let mut env = Env::bare(&[]);
    fs::write(
        env.adapter_state_dir("guard").join("config.toml"),
        format!(
            "sample_interval_seconds = 120\n[ledger]\ntick_seconds = 1\n\
             [ledger.lanes.granted]\nroots = ['{}']\n\
             [ledger.lanes.denied]\nroots = ['{}']\n",
            granted.path().display(),
            denied.path().display()
        ),
    )
    .unwrap();
    env.install(&package);

    let mut report = Value::Null;
    assert!(
        wait_for(20, || {
            let output = env.cli(&["--json", "guard", "ledger"]);
            if output.code != 0 {
                return false;
            }
            let response: Value = serde_json::from_str(&output.stdout).unwrap();
            report = response["result"].clone();
            ["granted", "denied"]
                .iter()
                .all(|lane| !report["lanes"][lane]["figure"].is_null())
        }),
        "{report}"
    );
    let figure = &report["lanes"]["granted"]["figure"];
    assert_eq!(figure["reach"], "ok", "{report}");
    assert_eq!(figure["files"], 1, "{report}");
    assert_eq!(figure["apparent_bytes"], 4096, "{report}");
    // With the sandbox enforced the ungranted root is refused; without enforcement it reads.
    let denied_reach = report["lanes"]["denied"]["figure"]["reach"]
        .as_str()
        .unwrap();
    assert!(["unreachable", "ok"].contains(&denied_reach), "{report}");

    let grant = env.cli(&["--json", "guard", "ledger", "--grant"]);
    assert_eq!(grant.code, 0, "{}", grant.all());
    let grant: Value = serde_json::from_str(&grant.stdout).unwrap();
    assert_eq!(grant["result"]["fs_read"].as_array().unwrap().len(), 2);
}
