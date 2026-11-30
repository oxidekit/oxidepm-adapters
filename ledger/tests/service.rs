#[path = "common/service.rs"]
mod service;

mod common;

use std::fs;

use common::{add_gate, gate, row};
use oxidepm_adapter_ledger::RowState;
use service::{invoke, result, setup};

#[test]
fn relayed_verbs_change_show_undo_and_verify_a_ledger() {
    let Some(env) = setup() else { return };
    let mut item = row("build", 5, 3, RowState::Running);
    add_gate(&mut item, "initial");
    let original = serde_json::to_string(&item).unwrap();
    let name = "roadmap";

    assert_eq!(result(invoke(&env, &[], &["show", name]))["percent"], 0);
    let preview = result(invoke(&env, &["--dry-run"], &["add", name, &original]));
    assert_eq!(preview["dry_run"], true);
    assert!(!env.adapter_state_dir("ledger").join("ledgers").exists());
    result(invoke(&env, &[], &["add", name, &original]));

    item.steps = 10;
    let moved = serde_json::to_string(&item).unwrap();
    let refused = invoke(&env, &[], &["set", name, &moved]);
    assert_eq!(refused.code, 2, "{}", refused.all());
    assert!(refused.all().contains("requires a new evidence link"));
    add_gate(&mut item, "built");
    result(invoke(
        &env,
        &[],
        &["set", name, &serde_json::to_string(&item).unwrap()],
    ));
    let show = result(invoke(&env, &[], &["show", name]));
    assert_eq!(show["percent"], 100);
    assert_eq!(show["rows"][0]["steps"], 10);
    assert_eq!(
        show["rows"][0]["evidence"][1]["verification"],
        "unverified: outside the grant"
    );
    assert!(env
        .cli_raw(&["ledger", "show", name])
        .stdout
        .contains("100%"));

    let revert = serde_json::to_string(&gate("revert")).unwrap();
    result(invoke(
        &env,
        &[],
        &["undo", name, "build", "--evidence", &revert],
    ));
    let show = result(invoke(&env, &[], &["show", name]));
    assert_eq!(show["percent"], 30);
    assert_eq!(show["rows"][0]["steps"], 3);
    let history = result(invoke(&env, &[], &["history", name, "--after", "1"]));
    let records = history["records"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["entry"]["operation"], "undo");
    assert_eq!(records[1]["entry"]["evidence"]["ref"], "revert");
    assert_eq!(result(invoke(&env, &[], &["verify", name]))["records"], 3);

    let path = env
        .adapter_state_dir("ledger")
        .join("ledgers/roadmap/history.jsonl");
    let bytes = fs::read_to_string(&path).unwrap();
    fs::write(&path, bytes.replacen("Build the test fixture", "Edited", 1)).unwrap();
    let verify = env.cli_raw(&["ledger", "verify", name]);
    assert_eq!(verify.code, 1, "{}", verify.all());
    assert!(verify.stderr.contains("history line 1"), "{}", verify.all());
}
