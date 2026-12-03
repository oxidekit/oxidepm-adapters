use std::fs;
use std::path::Path;

use serde_json::{json, Value};

fn manifest() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifest.json");
    serde_json::from_slice(&fs::read(path).expect("read the adapter manifest")).unwrap()
}

#[test]
fn the_network_grant_lists_only_loopback_hosts() {
    let permissions = &manifest()["permissions"];
    assert_eq!(permissions["network"]["mode"], "outbound");
    assert_eq!(
        permissions["network"]["hosts"],
        json!(["127.0.0.1", "localhost", "::1"])
    );
    assert_eq!(
        permissions["requires_enforcement"],
        json!(["fs_read", "fs_write", "spawn"])
    );
    assert_eq!(permissions["events"], json!([]));
    assert_eq!(permissions["env_pass"], json!([]));
}

#[test]
fn the_relayed_verb_declares_dry_run_and_has_a_short_args_summary() {
    let manifest = manifest();
    let verbs = manifest["provides"]["verbs"].as_array().unwrap();
    let explain: Vec<_> = verbs
        .iter()
        .filter(|verb| verb["name"] == "explain")
        .collect();
    assert_eq!(explain.len(), 1);
    let verb = explain[0];
    assert_eq!(verb["name"], "explain");
    assert_eq!(verb["tier"], "caution");
    assert_eq!(verb["mode"], "relayed");
    assert_eq!(verb["writes"], true);
    assert_eq!(verb["dry_run"], true);
    assert_eq!(verb["max_runtime_secs"], 120);
    let summary = verb["args_summary"].as_str().unwrap();
    assert!(!summary.is_empty() && summary.len() <= 120);
}

#[test]
fn advice_is_a_read_only_caution_verb_with_a_short_deadline() {
    let manifest = manifest();
    let verbs = manifest["provides"]["verbs"].as_array().unwrap();
    let advice: Vec<_> = verbs
        .iter()
        .filter(|verb| verb["name"] == "advise")
        .collect();
    assert_eq!(advice.len(), 1);
    let verb = advice[0];
    assert_eq!(verb["tier"], "caution");
    assert_eq!(verb["mode"], "relayed");
    assert_eq!(verb["writes"], false);
    assert_eq!(verb["dry_run"], false);
    assert_eq!(verb["max_runtime_secs"], 30);
    let args = verb["args_summary"].as_str().unwrap();
    assert!(!args.is_empty() && args.len() <= 120);
}
