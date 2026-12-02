#[path = "common/service.rs"]
mod service;

mod common;

use oxidepm_adapter_ledger::RowState;
use oxidepm_runtime_testkit::{Env, Run};
use serde_json::{json, Value};
use service::{agent_rpc, approval_state, approve, invoke, result, setup};

fn add_stage(env: &Env) {
    let row = common::row("build", 1, 0, RowState::Open);
    let input = serde_json::to_string(&row).unwrap();
    result(invoke(env, &[], &["add", "release", &input]));
}

fn request(env: &Env) -> Value {
    result(invoke(env, &[], &["stage", "request", "release", "Build"]))["approval"].clone()
}

fn sign_off(env: &Env, options: &[&str], id: &str) -> Run {
    invoke(env, options, &["stage", "sign-off", "release", "Build", id])
}

#[test]
fn stage_sign_off_requires_and_consumes_a_human_approval() {
    let Some(env) = setup() else { return };
    add_stage(&env);
    let missing = invoke(&env, &[], &["stage", "sign-off", "release", "Build"]);
    assert_ne!(missing.code, 0, "{}", missing.all());
    let approval = request(&env);
    let id = approval["id"].as_str().unwrap();
    assert_eq!(approval["requester"], "adapter:ledger");
    assert_eq!(approval["state"], "pending");
    let premature = sign_off(&env, &[], id);
    assert_ne!(premature.code, 0, "{}", premature.all());
    assert!(
        premature.all().contains("expected approved"),
        "{}",
        premature.all()
    );

    approve(&env, id);
    let preview = sign_off(&env, &["--dry-run"], id);
    assert_ne!(preview.code, 0, "{}", preview.all());
    let refused = agent_rpc(
        &env,
        json!({
            "type": "adapter", "op": "invoke", "verb": "ledger",
            "cwd": env.project(), "argv": ["stage", "sign-off", "release", "Build", id],
        }),
    );
    assert_eq!(refused["code"], "E_POLICY_DENIED", "{refused}");
    assert_eq!(approval_state(&env, id), "approved");

    let record = result(sign_off(&env, &[], id))["record"].clone();
    assert_eq!(record["entry"]["operation"], "sign_off");
    assert_eq!(record["entry"]["stage_sign_off"]["approval_id"], id);
    assert_eq!(record["entry"]["stage_sign_off"]["stage"], "Build");
    assert_eq!(
        record["entry"]["stage_sign_off"]["approved_by"],
        "human:cli"
    );
    assert_eq!(
        record["entry"]["stage_sign_off"]["subject_sha256"],
        approval["subject_sha256"]
    );
    assert_eq!(approval_state(&env, id), "consumed");
    let repeat = sign_off(&env, &[], id);
    assert_ne!(repeat.code, 0, "{}", repeat.all());
    assert!(
        repeat.all().contains("approval is consumed"),
        "{}",
        repeat.all()
    );
    let history = result(invoke(&env, &[], &["history", "release"]));
    assert_eq!(history["records"].as_array().unwrap().len(), 2);
    assert_eq!(history["records"][1], record);
    assert_eq!(
        result(invoke(&env, &[], &["verify", "release"]))["records"],
        2
    );
}

#[test]
fn stage_sign_off_is_bound_to_the_approved_rows() {
    let Some(env) = setup() else { return };
    add_stage(&env);
    let approval = request(&env);
    let id = approval["id"].as_str().unwrap();
    approve(&env, id);

    let mut row = common::row("build", 1, 1, RowState::Running);
    common::add_gate(&mut row, "packaging");
    let input = serde_json::to_string(&row).unwrap();
    result(invoke(&env, &[], &["set", "release", &input]));
    let refused = sign_off(&env, &[], id);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("action does not match"),
        "{}",
        refused.all()
    );
    assert_eq!(approval_state(&env, id), "approved");
    assert_eq!(
        result(invoke(&env, &[], &["verify", "release"]))["records"],
        2
    );
}

#[test]
fn a_stage_approval_from_the_agent_socket_stays_with_its_requester() {
    let Some(env) = setup() else { return };
    add_stage(&env);
    let binding = request(&env);
    let agent = agent_rpc(
        &env,
        json!({
            "type": "approval.request", "kind": binding["kind"],
            "subject": binding["subject"], "subject_sha256": binding["subject_sha256"],
            "purpose": "Sign off on the Build stage"
        }),
    );
    let id = agent["approval"]["id"].as_str().unwrap();
    assert_eq!(agent["approval"]["requester"], "ai:builder");
    let inbox = env.rpc(json!({"type": "approval.list", "state": "pending"}));
    assert!(inbox["approvals"]
        .as_array()
        .unwrap()
        .contains(&agent["approval"]));
    approve(&env, id);
    let refused = sign_off(&env, &[], id);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("E_APPROVAL_NOT_FOUND"),
        "{}",
        refused.all()
    );
    assert_eq!(approval_state(&env, id), "approved");
    assert_eq!(
        result(invoke(&env, &[], &["verify", "release"]))["records"],
        1
    );
}
