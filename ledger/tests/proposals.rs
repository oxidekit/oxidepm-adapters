#[path = "common/service.rs"]
mod service;

mod common;

use std::io;

use oxidepm_adapter_ledger::proposals::ProposalApprovals;
use oxidepm_adapter_ledger::RowState;
use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_runtime_testkit::{Env, Run};
use serde_json::{json, Value};
use service::{agent_rpc, agent_rpc_as, approval_state, approve, invoke, result, setup};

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

fn file_proposal(env: &Env, payload: &Value) -> String {
    approval_id(&request(
        env,
        "ledger",
        "release/build",
        &payload.to_string(),
    ))
}

fn approval_id(response: &Value) -> String {
    assert_eq!(response["type"], "approval", "{response}");
    response["approval"]["id"].as_str().unwrap().to_owned()
}

fn accept(env: &Env, id: &str) -> Run {
    invoke(env, &[], &["accept", id])
}

fn refuses(run: Run, message: &str) {
    assert_ne!(run.code, 0, "{}", run.all());
    assert!(run.all().contains(message), "{}", run.all());
}

fn history(env: &Env) -> Value {
    result(invoke(env, &[], &["history", "release"]))
}

fn human() -> ActorView {
    ActorView {
        class: "human".into(),
        label: "cli".into(),
    }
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

#[test]
fn a_pending_proposal_cannot_be_accepted() {
    let Some(env) = setup() else { return };
    add_row(&env, false);
    let id = file_proposal(&env, &payload());

    refuses(accept(&env, &id), "approval is pending. Expected approved");
    assert_eq!(approval_state(&env, &id), "pending");
    assert_eq!(history(&env)["records"].as_array().unwrap().len(), 1);
}

#[test]
fn an_approved_proposal_moves_the_row_once_and_records_requester_and_decider() {
    let Some(env) = setup() else { return };
    add_row(&env, false);
    let mut payload = payload();
    payload["evidence"][0]["verification"] = json!("verified");
    let id = file_proposal(&env, &payload);
    approve(&env, &id);
    refuses(
        invoke(&env, &["--dry-run"], &["accept", &id]),
        "accepting a proposal requires a live invocation",
    );
    assert_eq!(approval_state(&env, &id), "approved");

    let applied = result(accept(&env, &id));
    assert_eq!(applied["already_applied"], false);
    let after = &applied["record"]["entry"]["after"];
    assert_eq!(after["steps"], 2);
    assert_eq!(after["state"], "running");
    assert_eq!(after["updated_by"], "ai:builder");
    assert_eq!(after["detail_private"], "Internal packaging note");
    assert_eq!(after["weight"], 4);
    assert_eq!(
        after["evidence"][0]["verification"],
        "unverified: outside the grant"
    );

    let proposal_record = &applied["proposal_record"];
    assert_eq!(proposal_record["entry"]["operation"], "proposal_applied");
    assert_eq!(proposal_record["entry"]["approval_id"], id);
    assert_eq!(proposal_record["entry"]["requester"], "ai:builder");
    assert_eq!(proposal_record["entry"]["decider"], "human:cli");
    assert_eq!(approval_state(&env, &id), "consumed");

    let history = history(&env);
    assert_eq!(history["records"].as_array().unwrap().len(), 2);
    assert_eq!(history["records"][1], applied["record"]);
    assert_eq!(history["proposal_records"], json!([proposal_record]));
    let verified = result(invoke(&env, &[], &["verify", "release"]));
    assert_eq!(verified["records"], 2);
}

#[test]
fn accepting_twice_is_refused_as_already_applied() {
    let Some(env) = setup() else { return };
    add_row(&env, false);
    let id = file_proposal(&env, &payload());
    approve(&env, &id);
    result(accept(&env, &id));
    refuses(accept(&env, &id), "already applied");
    assert_eq!(history(&env)["records"].as_array().unwrap().len(), 2);

    let link = serde_json::to_string(&common::gate("rollback.json")).unwrap();
    result(invoke(
        &env,
        &[],
        &["undo", "release", "build", "--evidence", &link],
    ));
    refuses(accept(&env, &id), "already applied");
    assert_eq!(history(&env)["records"].as_array().unwrap().len(), 3);
}

#[test]
fn a_proposal_for_a_locked_row_follows_the_lock_rule() {
    let Some(env) = setup() else { return };
    add_row(&env, true);
    let id = file_proposal(&env, &payload());
    let preview = result(invoke(&env, &[], &["proposals", "show", &id]));
    assert_eq!(preview["locked"], true);
    assert!(preview["refusal"].is_null());
    approve(&env, &id);

    let applied = result(accept(&env, &id));
    assert_eq!(applied["record"]["entry"]["after"]["locked"], true);
    assert_eq!(applied["record"]["entry"]["after"]["steps"], 2);
}

#[test]
fn a_proposal_missing_evidence_is_refused_with_the_evidence_rule_text() {
    let Some(env) = setup() else { return };
    add_row(&env, false);
    let mut payload = payload();
    payload["evidence"] = json!([]);
    let id = file_proposal(&env, &payload);
    let rule = "a progress change requires a new evidence link";
    let preview = result(invoke(&env, &[], &["proposals", "show", &id]));
    assert_eq!(preview["refusal"], rule);
    approve(&env, &id);
    refuses(accept(&env, &id), rule);
    assert_eq!(approval_state(&env, &id), "approved");
    assert_eq!(history(&env)["records"].as_array().unwrap().len(), 1);
}

#[test]
fn an_oversized_or_unknown_key_payload_is_refused() {
    let Some(env) = setup() else { return };
    add_row(&env, false);
    let oversized = " ".repeat(1025);
    let response = request(&env, "ledger", "release/build", &oversized);
    assert_eq!(response["code"], "E_BAD_REQUEST", "{response}");
    let mut payload = payload();
    payload["move"]["locked"] = json!(false);
    let id = file_proposal(&env, &payload);
    refuses(
        invoke(&env, &[], &["proposals", "show", &id]),
        "unknown field",
    );
    approve(&env, &id);
    refuses(accept(&env, &id), "unknown field");
    assert_eq!(approval_state(&env, &id), "approved");
    assert_eq!(history(&env)["records"].as_array().unwrap().len(), 1);
}

#[test]
fn a_payload_must_name_the_approval_subject() {
    let Some(env) = setup() else { return };
    add_row(&env, false);
    let id = approval_id(&request(
        &env,
        "ledger",
        "release/another",
        &payload().to_string(),
    ));
    approve(&env, &id);
    refuses(accept(&env, &id), "do not match the approval subject");
    assert_eq!(history(&env)["records"].as_array().unwrap().len(), 1);
}

#[test]
fn a_payload_that_does_not_match_its_digest_is_refused() {
    let Some(env) = setup() else { return };
    add_row(&env, false);
    let mut payload = payload();
    let id = file_proposal(&env, &payload);
    approve(&env, &id);

    let mut response = env.rpc(json!({"type": "approval.show", "id": id}));
    payload["move"]["step"] = json!(3);
    response["approval"]["payload"] = json!(payload.to_string());
    let approvals = ProposalApprovals {
        actor: &human(),
        request: &|request| {
            assert_eq!(request["type"], "approval.show");
            Ok(response.clone())
        },
    };
    let state = env.adapter_state_dir("ledger");
    let Err(error) = approvals.accept(&state, &id, false) else {
        panic!("mismatched proposal was accepted");
    };
    assert!(error
        .to_string()
        .contains("does not match its SHA-256 digest"));
    assert_eq!(approval_state(&env, &id), "approved");
    assert_eq!(history(&env)["records"].as_array().unwrap().len(), 1);
}

#[test]
fn an_agent_cannot_run_proposals_or_accept() {
    let Some(env) = setup() else { return };
    add_row(&env, true);
    let id = file_proposal(&env, &payload());
    approve(&env, &id);

    for argv in [
        vec!["proposals"],
        vec!["proposals", "show", &id],
        vec!["accept", &id],
    ] {
        let response = agent_rpc_as(
            &env,
            "human:operator",
            json!({
                "type": "adapter", "op": "invoke", "verb": "ledger",
                "cwd": env.project(), "argv": argv,
            }),
        );
        assert_eq!(response["code"], "E_POLICY_DENIED", "{response}");
    }
    assert_eq!(approval_state(&env, &id), "approved");
    assert_eq!(history(&env)["records"].as_array().unwrap().len(), 1);
}

#[test]
fn ledger_checks_the_actor_before_accessing_proposals() {
    let actor = ActorView {
        class: "ai".into(),
        label: "builder".into(),
    };
    let approvals = ProposalApprovals {
        actor: &actor,
        request: &|_| panic!("the host must not be called for an agent"),
    };
    let state = std::path::Path::new(".");
    let id = "apr_0123456789abcdef0123456789abcdef";
    for error in [
        approvals.list(0).err(),
        approvals.show(state, id).err(),
        approvals.accept(state, id, false).err(),
    ] {
        assert_eq!(error.unwrap().kind(), io::ErrorKind::PermissionDenied);
    }
}

#[test]
fn a_crash_between_write_and_consume_can_be_retried() {
    let Some(env) = setup() else { return };
    add_row(&env, false);
    let id = file_proposal(&env, &payload());
    approve(&env, &id);

    let state = env.adapter_state_dir("ledger");
    let journal = state.join("ledgers/release/history.jsonl");
    let approvals = ProposalApprovals {
        actor: &human(),
        request: &|request| {
            if request["type"] == "approval.consume" {
                assert_eq!(request["id"], id);
                assert_eq!(request["subject"], "release/build");
                assert_eq!(request["kind"], "ledger.move");
                assert_eq!(
                    request["subject_sha256"],
                    oxidepm_core::approval::payload_digest(&payload().to_string())
                );
                assert_eq!(
                    std::fs::read_to_string(&journal).unwrap().lines().count(),
                    2
                );
                return Err(io::Error::other("approval transport interrupted"));
            }
            assert_eq!(request["type"], "approval.show");
            Ok(env.rpc(request))
        },
    };
    let first = approvals.accept(&state, &id, false).unwrap();
    assert!(!first.already_applied);
    assert!(first
        .warning
        .unwrap()
        .contains("approval transport interrupted"));
    assert_eq!(approval_state(&env, &id), "approved");
    let saved = std::fs::read(&journal).unwrap();
    let history_before_retry = history(&env);
    assert_eq!(
        history_before_retry["proposal_records"][0]["entry"]["approval_id"],
        id
    );

    let retry = result(accept(&env, &id));
    assert_eq!(retry["already_applied"], true);
    assert!(retry["warning"].is_null());
    assert_eq!(std::fs::read(&journal).unwrap(), saved);
    assert_eq!(history(&env), history_before_retry);
    assert_eq!(approval_state(&env, &id), "consumed");
}

#[test]
fn proposals_for_other_adapters_are_invisible() {
    let Some(env) = setup() else { return };
    add_row(&env, false);
    let other = approval_id(&request(
        &env,
        "notes",
        "release/build",
        &payload().to_string(),
    ));
    let own = file_proposal(&env, &payload());
    let listed = result(invoke(&env, &[], &["proposals"]));
    assert_eq!(listed["proposals"].as_array().unwrap().len(), 1);
    assert_eq!(listed["proposals"][0]["id"], own);

    approve(&env, &other);
    refuses(
        invoke(&env, &[], &["proposals", "show", &other]),
        "E_APPROVAL_NOT_FOUND",
    );
    refuses(accept(&env, &other), "E_APPROVAL_NOT_FOUND");
    assert_eq!(approval_state(&env, &other), "approved");
}
