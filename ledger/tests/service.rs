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

#[test]
fn relayed_export_prints_public_json_and_widget_output() {
    use serde_json::{json, Value};

    let Some(env) = setup() else { return };
    let mut item = row("build", 5, 3, RowState::Running);
    item.title = "Prepare\u{85} release".into();
    item.updated_at = oxidepm_adapter_ledger::stale::now_ms();
    item.detail_private = "CANARY-PRIVATE-7f3a".into();
    item.updated_by = item.detail_private.clone();
    item.feeder = Some(item.detail_private.clone());
    add_gate(&mut item, "CANARY-PRIVATE-7f3a");
    let original = serde_json::to_string(&item).unwrap();
    result(invoke(&env, &[], &["add", "release", &original]));

    let widget = env.cli_raw(&["ledger", "export", "release", "--format", "bar"]);
    assert_eq!(widget.code, 0, "{}", widget.all());
    assert!(widget.stderr.is_empty(), "{}", widget.all());
    assert!(!widget.stdout.contains("CANARY-PRIVATE-7f3a"));
    assert_eq!(widget.stdout.lines().count(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&widget.stdout).unwrap(),
        json!({
            "text": "release 30%", "tooltip": "release: 30% (road 1)\nbuild ●●●○○○○○○○ running [Build] Prepare\\u{85} release (live stale (unknown_feeder))",
            "class": "ok", "percentage": 30,
        })
    );

    let raw = env.cli_raw(&["ledger", "export", "release", "--format", "json"]);
    assert_eq!(raw.code, 0, "{}", raw.all());
    assert_eq!(raw.stdout.lines().count(), 1);
    assert!(!raw.stdout.contains("CANARY-PRIVATE-7f3a"));
    let data: Value = serde_json::from_str(&raw.stdout).unwrap();
    assert_eq!(data["name"], "release");
    assert_eq!(data["rows"][0]["title"], item.title);
    assert_eq!(
        data["rows"][0]["live"],
        json!({
            "done": null, "total": null, "stale": true, "reason": "unknown_feeder"
        })
    );
    assert_eq!(
        data["rows"][0]["evidence"],
        json!([{"kind": "gate", "ref": null}])
    );
    assert!(data["next_after"].is_null());

    let mut result_page = result(invoke(&env, &[], &["export", "release", "--format", "bar"]));
    result_page["generated_at"] = data["generated_at"].clone();
    assert_eq!(result_page, data);

    let selected = env.cli_raw(&[
        "ledger", "export", "release", "--format", "chat", "--stage", "Build", "--colour", "emoji",
    ]);
    assert_eq!(selected.code, 0, "{}", selected.all());
    assert!(selected.stdout.contains("🟡🟡🟡⚪⚪⚪⚪⚪⚪⚪"));
    let next = result(invoke(
        &env,
        &[],
        &["export", "release", "--after", "build", "--format", "json"],
    ));
    assert_eq!(next["rows"], json!([]));

    let response = service::agent_rpc(
        &env,
        json!({
            "type": "adapter", "op": "invoke", "verb": "ledger",
            "cwd": env.project(), "argv": ["export", "release", "--format", "json"],
        }),
    );
    assert_eq!(response["code"], "E_POLICY_DENIED", "{response}");
    let before = env
        .adapter_state_dir("ledger")
        .join("ledgers")
        .join("absent");
    let empty = result(invoke(
        &env,
        &["--dry-run"],
        &["export", "absent", "--format", "json"],
    ));
    assert_eq!(empty["rows"], json!([]));
    assert!(!before.exists());
}

#[test]
fn relayed_json_handles_one_row_that_exceeds_a_stdout_message() {
    use oxidepm_adapter_ledger::{Change, Store};
    use serde_json::Value;

    let Some(env) = setup() else { return };
    let store = Store::open(&env.adapter_state_dir("ledger"), "wide").unwrap();
    let mut item = row("many", 1, 0, RowState::Open);
    item.title = "\u{85}".repeat(7_000);
    item.detail_public = "\u{85}".repeat(7_000);
    store.change(Change::Add(item.clone()), false).unwrap();

    let raw = env.cli_raw(&["ledger", "export", "wide", "--format", "json"]);
    assert_eq!(raw.code, 0, "{}", raw.stderr);
    let parsed: Value = serde_json::from_str(&raw.stdout).unwrap();
    assert_eq!(parsed["rows"][0]["title"], item.title);
    assert_eq!(parsed["rows"][0]["detail_public"], item.detail_public);

    item.title = "\u{85}".repeat(12_000);
    store.change(Change::Set(item.clone()), false).unwrap();
    let raw = env.cli_raw(&["ledger", "export", "wide", "--format", "json"]);
    assert!(raw.stdout.is_empty());
    assert!(
        raw.stderr.contains("oxidepm --json ledger export"),
        "{}",
        raw.stderr
    );
    let data = result(invoke(&env, &[], &["export", "wide", "--format", "json"]));
    assert_eq!(data["rows"][0]["title"], item.title);
    assert_eq!(data["rows"][0]["detail_public"], item.detail_public);
}
