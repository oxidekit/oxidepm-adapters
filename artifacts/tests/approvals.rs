#[path = "common/service.rs"]
mod service;

use oxidepm_runtime_testkit::{Env, Run};
use serde_json::{json, Value};
use service::{agent_rpc, approve, invoke, result, setup};

fn add(env: &Env, pattern: &str) -> String {
    let added = result(invoke(
        env,
        &[],
        &["protect", "add", pattern, "--reason", "keep the evidence"],
    ));
    added["rule"]["id"].as_str().unwrap().to_string()
}

fn request(env: &Env, id: &str) -> Value {
    result(invoke(env, &[], &["protect", "remove-request", id]))["approval"].clone()
}

fn remove(env: &Env, rule: &str, approval: &str) -> Run {
    invoke(env, &[], &["protect", "remove", rule, approval])
}

fn approval_state(env: &Env, id: &str) -> Value {
    env.rpc(json!({"type": "approval.show", "id": id}))["approval"]["state"].clone()
}

fn rule_count(env: &Env) -> usize {
    result(invoke(env, &[], &["protect", "list"]))["rules"]
        .as_array()
        .unwrap()
        .len()
}

#[test]
fn removal_needs_an_approval_and_each_approval_works_once() {
    let Some(env) = setup() else { return };
    let rule = add(&env, "/data/evidence");

    let bare = invoke(&env, &[], &["protect", "remove", &rule]);
    assert_ne!(bare.code, 0, "{}", bare.all());
    assert!(bare.all().contains("remove-request"), "{}", bare.all());
    assert_eq!(rule_count(&env), 1);

    let approval = request(&env, &rule);
    let id = approval["id"].as_str().unwrap();
    assert_eq!(approval["requester"], "adapter:artifacts");
    assert_eq!(approval["kind"], "artifacts.protect.remove");
    assert_eq!(approval["subject"], "/data/evidence");
    assert_eq!(approval["state"], "pending");
    let premature = remove(&env, &rule, id);
    assert_ne!(premature.code, 0, "{}", premature.all());
    assert!(
        premature.all().contains("expected approved"),
        "{}",
        premature.all()
    );
    let preview = invoke(&env, &["--dry-run"], &["protect", "remove", &rule, id]);
    assert_ne!(preview.code, 0, "{}", preview.all());

    approve(&env, id);
    let removed = result(remove(&env, &rule, id));
    assert_eq!(removed["record"]["entry"]["operation"], "remove");
    assert_eq!(removed["record"]["entry"]["approval_id"], id);
    assert_eq!(
        removed["record"]["entry"]["digest"],
        approval["subject_sha256"]
    );
    assert_eq!(removed["record"]["entry"]["approved_by"], "human:cli");
    assert_eq!(approval_state(&env, id), "consumed");
    assert_eq!(rule_count(&env), 0);
    let free = invoke(&env, &[], &["protect", "check", "/data/evidence/x"]);
    assert_eq!(free.code, 0, "{}", free.all());
    assert_eq!(
        result(invoke(&env, &[], &["protect", "verify"]))["records"],
        2
    );

    // the same rule comes back; the used approval cannot remove it again
    assert_eq!(add(&env, "/data/evidence"), rule);
    let reused = remove(&env, &rule, id);
    assert_ne!(reused.code, 0, "{}", reused.all());
    assert!(
        reused.all().contains("approval is consumed"),
        "{}",
        reused.all()
    );
    assert_eq!(rule_count(&env), 1);
}

#[test]
fn an_approval_for_another_rule_does_not_remove_this_one() {
    let Some(env) = setup() else { return };
    let first = add(&env, "/data/first");
    let second = add(&env, "/data/second");
    let approval = request(&env, &first);
    let id = approval["id"].as_str().unwrap();
    approve(&env, id);
    let refused = remove(&env, &second, id);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("action does not match"),
        "{}",
        refused.all()
    );
    assert_eq!(approval_state(&env, id), "approved");
    assert_eq!(rule_count(&env), 2);
    result(remove(&env, &first, id));
    assert_eq!(rule_count(&env), 1);
}

#[test]
fn a_long_pattern_can_still_be_removed() {
    let Some(env) = setup() else { return };
    let pattern = format!("/data/{}", "long-name/".repeat(60).trim_end_matches('/'));
    assert!(pattern.len() > 256);
    let rule = add(&env, &pattern);
    let approval = request(&env, &rule);
    let id = approval["id"].as_str().unwrap();
    assert!(approval["subject"].as_str().unwrap().len() <= 256);
    approve(&env, id);
    result(remove(&env, &rule, id));
    assert_eq!(rule_count(&env), 0);
}

#[test]
fn an_agent_cannot_add_remove_or_approve_its_way_to_a_removal() {
    let Some(env) = setup() else { return };
    let rule = add(&env, "/data/evidence");
    for argv in [
        json!(["protect", "add", "/data/other", "--reason", "agent"]),
        json!(["protect", "remove-request", rule]),
        json!([
            "protect",
            "remove",
            rule,
            "apr_00000000000000000000000000000000"
        ]),
    ] {
        let refused = agent_rpc(
            &env,
            json!({
                "type": "adapter", "op": "invoke", "verb": "artifacts",
                "cwd": env.project(), "argv": argv,
            }),
        );
        assert_eq!(refused["code"], "E_POLICY_DENIED", "{refused}");
    }

    // an approval the agent asks for itself belongs to the agent, not to the adapter
    let binding = request(&env, &rule);
    let forged = agent_rpc(
        &env,
        json!({
            "type": "approval.request", "kind": binding["kind"],
            "subject": binding["subject"], "subject_sha256": binding["subject_sha256"],
            "purpose": "Remove the protection"
        }),
    );
    let id = forged["approval"]["id"].as_str().unwrap();
    assert_eq!(forged["approval"]["requester"], "ai:builder");
    approve(&env, id);
    let refused = remove(&env, &rule, id);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("E_APPROVAL_NOT_FOUND"),
        "{}",
        refused.all()
    );
    assert_eq!(approval_state(&env, id), "approved");
    assert_eq!(rule_count(&env), 1);
}
