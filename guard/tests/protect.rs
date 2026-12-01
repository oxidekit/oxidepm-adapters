use std::fs;
use std::os::unix::fs::symlink;
use std::sync::Arc;
use std::time::Instant;

use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::ledger::protect::Protection;
use oxidepm_adapter_guard::ledger::Ledger;
use serde_json::{json, Value};

#[test]
fn protection_config_rejects_invalid_paths_and_names() {
    for (setting, code) in [
        (
            "protected_paths = ['relative']",
            "E_GUARD_CONFIG_PROTECTED_PATH",
        ),
        (
            "protected_paths = ['/srv/../data']",
            "E_GUARD_CONFIG_PROTECTED_PATH",
        ),
        ("protected_names = ['a/b']", "E_GUARD_CONFIG_PROTECTED_NAME"),
        (
            "protected_names = ['evidence/']",
            "E_GUARD_CONFIG_PROTECTED_NAME",
        ),
        ("protected_names = ['..']", "E_GUARD_CONFIG_PROTECTED_NAME"),
        ("protected_names = ['.']", "E_GUARD_CONFIG_PROTECTED_NAME"),
    ] {
        let error = Config::parse(setting).unwrap_err().to_string();
        assert!(error.starts_with(code), "{setting}: {error}");
    }
}

#[test]
fn the_scan_records_prefixes_and_names_without_following_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("lane");
    let evidence = root.join("records/evidence");
    let protected = root.join("protected");
    fs::create_dir_all(&evidence).unwrap();
    fs::create_dir(&protected).unwrap();
    fs::write(evidence.join("file"), b"evidence").unwrap();
    fs::write(protected.join("file"), b"kept").unwrap();
    symlink(&protected, root.join("link")).unwrap();
    let config = Config::parse(&format!(
        "protected_paths = ['{}']\nprotected_names = ['evidence']\n\
         [ledger.lanes.build]\nroots = ['{}']\n",
        protected.display(),
        root.display()
    ))
    .unwrap();
    let protection = Arc::new(Protection::new(
        &config.protected_paths,
        &config.protected_names,
    ));
    let mut ledger =
        Ledger::open_with_protection(dir.path(), &config.ledger, protection, Instant::now());
    assert!(ledger.tick(Instant::now()).finished);
    let report = json!(ledger.report());
    let figure = &report["lanes"]["build"]["figure"];
    assert_eq!(figure["files"], 2);
    assert_eq!(figure["symlinks"], 1);
    assert_eq!(figure["apparent_bytes"], 12);
    let hits = figure["protected_hits"].as_array().unwrap();
    assert!(hits.contains(&json!("protected")));
    assert!(hits.contains(&json!("records/evidence")));
    assert!(!hits.contains(&json!("link")));
    assert!(matches!(figure["newest_modified"], Value::String(_)));
}

#[test]
fn protection_uses_the_scan_budget_and_caps_the_reported_hits() {
    use std::time::Duration;

    use oxidepm_adapter_guard::ledger::scan::{Budget, LaneScan, Step};

    let dir = tempfile::tempdir().unwrap();
    for n in 0..100 {
        let child = dir.path().join(n.to_string());
        fs::create_dir(&child).unwrap();
        fs::write(child.join("evidence"), b"record").unwrap();
    }
    let protection = Arc::new(Protection::new(&[], &["evidence".into()]));
    let mut scan = LaneScan::with_protection(&[dir.path().to_owned()], protection);
    let budget = Budget {
        max_ops: 32,
        max_time: Duration::from_millis(200),
    };
    let mut steps = 0;
    loop {
        steps += 1;
        match scan.step(budget) {
            Step::More { ops } => assert!(ops <= budget.max_ops),
            Step::Done { ops, figure } => {
                assert!(ops <= budget.max_ops);
                assert_eq!(figure.files, 100);
                assert_eq!(figure.protected_hits.len(), 64);
                assert!(steps > 1);
                break;
            }
        }
    }
}

#[test]
fn older_figures_load_and_refresh_their_protection_before_use() {
    use oxidepm_adapter_guard::ledger::cache::Cache;

    let state = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let config = Config::parse(&format!(
        "[ledger.lanes.build]\nroots = ['{}']\n",
        root.path().display()
    ))
    .unwrap();
    let mut original = Ledger::open(state.path(), &config.ledger, Instant::now());
    assert!(original.tick(Instant::now()).finished);
    let file = state.path().join("ledger.json");
    let mut legacy: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("protection");
    let figure = legacy["lanes"]["build"]["figure"].as_object_mut().unwrap();
    figure.remove("protected_hits");
    figure.remove("newest_modified");
    fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();

    let cache = Cache::load(state.path());
    let figure = &cache.lanes["build"].figure;
    assert!(figure.protected_hits.is_empty());
    assert_eq!(figure.newest_modified, None);

    let mut current = Ledger::open(state.path(), &config.ledger, Instant::now());
    assert!(current.report().lanes["build"].scanning);
    assert!(current.tick(Instant::now()).finished);
    assert!(!current.report().lanes["build"].scanning);
    assert!(current.report().lanes["build"]
        .figure
        .as_ref()
        .unwrap()
        .newest_modified
        .is_some());
}

#[test]
fn orphan_config_rejects_invalid_parents() {
    for parent in ["relative", "/srv/../data", "/"] {
        let setting = format!("[ledger.orphans]\nparents = ['{parent}']");
        let error = Config::parse(&setting).unwrap_err().to_string();
        assert!(
            error.starts_with("E_GUARD_CONFIG_ORPHANS"),
            "{setting}: {error}"
        );
    }
}

#[test]
fn lane_state_previews_and_saves_a_batch() {
    use std::os::unix::fs::PermissionsExt;

    let env = guard_env("", &[]);
    let state = env.adapter_state_dir("guard").join("lane-states.json");
    let preview = result(
        &env,
        &[
            "--dry-run",
            "--json",
            "guard",
            "ledger",
            "lane-state",
            "one=active",
            "two=merged",
        ],
    );
    assert_eq!(preview["dry_run"], true);
    assert!(!state.exists());
    result(
        &env,
        &[
            "--json",
            "guard",
            "ledger",
            "lane-state",
            "one=active",
            "two=merged",
        ],
    );
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let before = fs::read(&state).unwrap();
    let invalid = env.cli(&[
        "guard",
        "ledger",
        "lane-state",
        "one=finished",
        "two=unknown",
    ]);
    assert_ne!(invalid.code, 0);
    assert_eq!(fs::read(&state).unwrap(), before);
    let listed = result(&env, &["--json", "guard", "ledger", "lane-state", "--list"]);
    assert_eq!(listed["lanes"]["one"]["state"], "active");
    assert_eq!(listed["lanes"]["two"]["state"], "merged");
    assert_eq!(
        listed["lanes"]["one"]["updated_at"],
        listed["lanes"]["two"]["updated_at"]
    );
    assert!(listed["lanes"]["one"]["updated_at"].is_string());
}

fn guard_env(settings: &str, grants: &[&std::path::Path]) -> oxidepm_runtime_testkit::Env {
    use oxidepm_runtime_testkit::{Adapter, Env};

    let mut package = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    );
    let mut manifest: Value = serde_json::from_str(&package.manifest).unwrap();
    manifest["permissions"]["fs"]["read"]
        .as_array_mut()
        .unwrap()
        .extend(grants.iter().map(|path| json!(path)));
    package.manifest = manifest.to_string();
    let mut env = Env::bare(&[]);
    fs::write(env.adapter_state_dir("guard").join("config.toml"), settings).unwrap();
    env.install(&package);
    env
}

fn result(env: &oxidepm_runtime_testkit::Env, args: &[&str]) -> Value {
    let output = env.cli(args);
    assert_eq!(output.code, 0, "{}", output.all());
    serde_json::from_str::<Value>(&output.stdout).unwrap()["result"].clone()
}

#[test]
fn the_report_sorts_lanes_and_keeps_protected_and_unknown_lanes_ineligible() {
    use std::time::{Duration, SystemTime};

    use oxidepm_runtime_testkit::wait_for;

    let parent = tempfile::tempdir().unwrap();
    let root = parent.path();
    let mut settings = format!(
        "protected_paths = ['{}/prefixed/keep']\nprotected_names = ['corpus']\n\
         [ledger]\ntick_seconds = 1\n\
         [ledger.orphans]\nparents = ['{}', '{}/unknown']\n\
         [ledger.leftovers]\nmin_age_days = 3\n",
        root.display(),
        root.display(),
        root.display()
    );
    let fixtures = [
        ("largest", "data", 32_768, 2),
        ("older", "data", 8_192, 8),
        ("recent", "data", 8_192, 2),
        ("prefixed", "keep/data", 16_384, 14),
        ("named", "records/corpus", 16_384, 13),
        ("unknown", "nested/data", 16_384, 5),
        ("orphaned", "data", 8_192, 8),
        ("fresh", "data", 16_384, 1),
    ];
    let now = SystemTime::now();
    for (name, rel, size, age) in fixtures {
        let lane = root.join(name);
        let path = lane.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut contents = vec![0; size];
        // Write a different payload per lane and make the blocks available to the extent query.
        for (index, chunk) in contents.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            chunk.copy_from_slice(
                &(index as u64 ^ u64::from(name.as_bytes()[0]))
                    .wrapping_mul(0x517c_c1b7_2722_0a95)
                    .to_ne_bytes(),
            );
        }
        fs::write(&path, contents).unwrap();
        if name == "named" {
            let ordinary = lane.join("ordinary");
            fs::write(&ordinary, b"ordinary output").unwrap();
            fs::File::open(ordinary)
                .unwrap()
                .set_modified(now - Duration::from_secs(14 * 86_400))
                .unwrap();
        }
        let modified = now - Duration::from_secs(age * 86_400 + 3600);
        for path in path.ancestors() {
            if path == root {
                break;
            }
            let file = fs::File::open(path).unwrap();
            file.set_modified(modified).unwrap();
            file.sync_all().unwrap();
        }
        if name != "orphaned" {
            settings.push_str(&format!(
                "[ledger.lanes.{name}]\nroots = ['{}']\n",
                lane.display()
            ));
        }
    }
    symlink(root.join("orphaned"), root.join("symlink")).unwrap();
    fs::write(root.join("file"), b"not a lane").unwrap();

    let env = guard_env(&settings, &[root]);
    let grant = result(&env, &["--json", "guard", "ledger", "--grant"]);
    assert!(grant["fs_read"].as_array().unwrap().contains(&json!(root)));
    result(
        &env,
        &[
            "--json",
            "guard",
            "ledger",
            "lane-state",
            "largest=merged",
            "older=finished",
            "recent=superseded",
            "prefixed=merged",
            "named=merged",
            "fresh=finished",
        ],
    );
    let mut rows = Vec::new();
    assert!(
        wait_for(25, || {
            let output = env.cli(&["guard", "ledger", "--leftovers", "--json"]);
            if output.code != 0 {
                return false;
            }
            let reply: Value = serde_json::from_str(&output.stdout).unwrap();
            rows = reply["result"]["rows"]
                .as_array()
                .unwrap_or_else(|| panic!("{reply}"))
                .clone();
            rows.len() == fixtures.len() && rows.iter().all(|row| row["reason"] != "scanning")
        }),
        "{rows:?}"
    );
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["lane"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "largest",
            "older",
            "orphan:orphaned",
            "recent",
            "prefixed",
            "named",
            "unknown",
            "fresh"
        ],
        "{rows:?}"
    );
    for row in &rows[..4] {
        assert!(row["reclaimable_bytes"].as_u64().unwrap() > 0, "{row}");
    }
    assert_eq!(rows[2]["state"], "orphan");
    assert_eq!(rows[2]["age_days"], 8);
    for row in &rows[4..6] {
        assert_eq!(row["protected"], true, "{row}");
        assert_eq!(row["reclaimable_bytes"], 0, "{row}");
        assert!(row["allocated_bytes"].as_u64().unwrap() > 0, "{row}");
    }
    assert_eq!(rows[4]["reason"], "protected");
    assert!(rows[4]["protected_hits"]
        .as_array()
        .unwrap()
        .contains(&json!("keep")));
    assert!(rows[5]["protected_hits"]
        .as_array()
        .unwrap()
        .contains(&json!("records/corpus")));
    assert_eq!(rows[6]["state"], "unknown");
    assert_eq!(rows[6]["reason"], "state");
    assert_eq!(rows[6]["reclaimable_bytes"], 0);
    assert_eq!(rows[7]["reason"], "age");
    assert_eq!(rows[7]["reclaimable_bytes"], 0);

    for (path, expected) in [
        (root.join("prefixed/keep/data"), true),
        (root.join("recent/data"), false),
    ] {
        let reply = result(
            &env,
            &[
                "--json",
                "guard",
                "ledger",
                "protect-check",
                path.to_str().unwrap(),
            ],
        );
        assert_eq!(reply["protected"], expected);
    }
}

#[test]
fn orphan_discovery_refreshes_with_the_scan_interval() {
    use std::time::Duration;

    let parent = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let config = Config::parse(&format!(
        "[ledger]\nmax_entries_per_tick = 2\nrescan_interval_seconds = 1\n\
         [ledger.orphans]\nparents = ['{}']\n",
        parent.path().display()
    ))
    .unwrap();
    let start = Instant::now();
    let mut ledger = Ledger::open(state.path(), &config.ledger, start);
    for _ in 0..4 {
        assert!(ledger.tick(start).ops <= 2);
    }
    assert!(ledger.report().lanes.is_empty());
    fs::create_dir(parent.path().join("new")).unwrap();

    let later = start + Duration::from_secs(1);
    for _ in 0..20 {
        assert!(ledger.tick(later).ops <= 2);
    }
    let report = ledger.report();
    let lane = &report.lanes["orphan:new"];
    assert!(lane.orphan);
    assert!(lane.figure.is_some());
}

#[test]
fn filesystem_names_without_utf8_do_not_break_the_ledger() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let parent = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let lane = parent.path().join(OsStr::from_bytes(b"build-\xff"));
    fs::create_dir(&lane).unwrap();
    let alias = state.path().join("kept");
    symlink(&lane, &alias).unwrap();
    let config = Config::parse(&format!(
        "protected_paths = ['{}']\n[ledger.orphans]\nparents = ['{}']\n",
        alias.display(),
        parent.path().display(),
    ))
    .unwrap();
    let now = Instant::now();
    let protection = Arc::new(Protection::new(&config.protected_paths, &[]));
    let mut ledger = Ledger::open_with_protection(state.path(), &config.ledger, protection, now);
    for _ in 0..10 {
        ledger.tick(now);
    }
    let report = serde_json::to_value(ledger.report()).unwrap();
    assert_eq!(
        report["lanes"]["orphan:build-\u{fffd}"]["figure"]["protected_hits"],
        json!(["."])
    );
    let cache = oxidepm_adapter_guard::ledger::cache::Cache::load(state.path());
    assert_eq!(cache.lanes["orphan:build-\u{fffd}"].roots, [lane]);
}

#[test]
fn trailing_separators_do_not_turn_a_final_link_into_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let kept = dir.path().join("kept");
    fs::create_dir(&kept).unwrap();
    let link = dir.path().join("link");
    symlink(&kept, &link).unwrap();
    let path = format!("{}/", link.display());
    let protection = Protection::new(&[kept], &[]);
    assert_eq!(protection.check(std::path::Path::new(&path)), None);
}
