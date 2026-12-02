#[path = "common/service.rs"]
mod service;

mod common;

use oxidepm_adapter_ledger::RowState;
use oxidepm_runtime_testkit::Env;
use serde_json::{json, Value};
use service::{agent_rpc, invoke, result, setup};

fn payload() -> Value {
    json!({
        "ledger": "release",
        "row": "build",
        "move": {"step": 2, "state": "running"},
        "evidence": [{"kind": "gate", "ref": "linux-build.json", "checksum": "a".repeat(64)}]
    })
}

fn request(env: &Env, handler: &str, subject: &str, payload: &str) -> Value {
    agent_rpc(
        env,
        json!({
            "type": "approval.request",
            "kind": "ledger.move",
            "handler": handler,
            "subject": subject,
            "purpose": "Record the package build",
            "payload": payload,
        }),
    )
}

fn add_row(env: &Env, locked: bool) {
    let mut row = common::row("build", 4, 0, RowState::Open);
    row.locked = locked;
    row.detail_private = "Internal packaging note".into();
    let input = serde_json::to_string(&row).unwrap();
    result(invoke(env, &[], &["add", "release", &input]));
}

fn history(env: &Env) -> Value {
    result(invoke(env, &[], &["history", "release"]))
}

#[test]
fn an_agent_proposal_appears_in_the_proposals_list() {
    let Some(env) = setup() else { return };
    add_row(&env, false);
    let payload = payload();
    let request = request(&env, "ledger", "release/build", &payload.to_string());
    assert_eq!(request["type"], "approval", "{request}");
    let approval = &request["approval"];

    let listed = result(invoke(&env, &[], &["proposals"]));
    assert_eq!(
        listed["proposals"],
        json!([{
            "id": approval["id"],
            "state": "pending",
            "subject": "release/build",
            "requester": "ai:builder",
            "expires_at": approval["expires_at"],
        }])
    );
    let id = approval["id"].as_str().unwrap();
    let preview = result(invoke(&env, &[], &["proposals", "show", id]));
    assert_eq!(preview["payload"], payload);
    assert_eq!(preview["before"], json!({"state": "open", "step": 0}));
    assert_eq!(preview["after"], json!({"state": "running", "step": 2}));
    assert_eq!(preview["locked"], false);
    assert_eq!(
        preview["evidence_added"][0]["verification"],
        "unverified: outside the grant"
    );
    assert!(preview["refusal"].is_null());
    let text = env.cli_raw(&["ledger", "proposals", "show", id]);
    assert_eq!(text.code, 0, "{}", text.all());
    assert!(text.stdout.contains("open (step 0) to running (step 2)"));
    assert!(text.stdout.contains("linux-build.json"));
    assert!(!text.stdout.contains("Internal packaging note"));
    assert_eq!(history(&env)["records"].as_array().unwrap().len(), 1);
}
