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
