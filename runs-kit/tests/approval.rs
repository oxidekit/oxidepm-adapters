use std::cell::RefCell;
use std::io;

use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_adapter_runs_kit::approval::{Approval, Gate, HostCall};
use oxidepm_adapter_runs_kit::plan::Plan;
use serde_json::{json, Value};

const ID: &str = "apr_0123456789abcdef0123456789abcdef";
const ADAPTER: &str = "runs-remote";

#[derive(Default)]
struct FakeHost {
    calls: RefCell<Vec<Value>>,
    reply: Value,
}

impl FakeHost {
    fn replying(reply: Value) -> Self {
        Self {
            reply,
            ..Self::default()
        }
    }
}

impl HostCall for FakeHost {
    fn request(&self, request: Value) -> io::Result<Value> {
        self.calls.borrow_mut().push(request);
        Ok(self.reply.clone())
    }
}

fn actor(class: &str) -> ActorView {
    ActorView {
        class: class.into(),
        label: "cli".into(),
    }
}

fn plan() -> Plan {
    Plan::new("runs.deploy", "Déploy to test", json!({"path":"/srv/test"})).unwrap()
}

fn pending(plan: &Plan) -> Value {
    json!({
        "type": "approval",
        "approval": {
            "id": ID,
            "requester": "adapter:runs-remote",
            "kind": plan.kind,
            "subject": plan.subject,
            "subject_sha256": plan.digest(),
            "state": "pending",
        }
    })
}

fn gate<'a>(host: &'a FakeHost, actor: &'a ActorView, dry_run: bool) -> Gate<'a> {
    Gate {
        host,
        adapter: ADAPTER,
        actor,
        dry_run,
    }
}

#[test]
fn request_sends_the_plan_and_bounded_purpose() {
    let plan = plan();
    let reply = pending(&plan);
    let host = FakeHost::replying(reply.clone());
    let purpose = "é".repeat(512);
    let result = gate(&host, &actor("human"), false)
        .request(&plan, &format!("\n\u{202e}{purpose}tail"))
        .unwrap();
    assert_eq!(result, reply["approval"]);
    assert_eq!(
        *host.calls.borrow(),
        [json!({
            "type": "approval.request",
            "kind": plan.kind,
            "subject": plan.subject,
            "subject_sha256": plan.digest(),
            "purpose": purpose,
            "ttl_secs": 600,
        })]
    );
}

#[test]
fn request_rejects_a_reply_with_a_different_binding() {
    let plan = plan();
    for field in [
        "requester",
        "kind",
        "subject",
        "subject_sha256",
        "state",
        "id",
    ] {
        let mut reply = pending(&plan);
        reply["approval"][field] = json!("unexpected");
        let host = FakeHost::replying(reply);
        let error = gate(&host, &actor("human"), false)
            .request(&plan, "Deploy")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{field}: {error}");
    }
}

#[test]
fn approval_calls_require_a_human_and_a_live_invocation() {
    let host = FakeHost::default();
    let plan = plan();
    for (class, dry_run, kind) in [
        ("ai", false, io::ErrorKind::PermissionDenied),
        ("adapter", false, io::ErrorKind::PermissionDenied),
        ("human", true, io::ErrorKind::InvalidInput),
    ] {
        let actor = actor(class);
        let gate = gate(&host, &actor, dry_run);
        assert_eq!(gate.request(&plan, "Deploy").unwrap_err().kind(), kind);
        assert_eq!(gate.consume(&plan, ID).unwrap_err().kind(), kind);
    }
    assert!(host.calls.borrow().is_empty());
}

#[test]
fn rejects_invalid_ids_and_kinds_before_calling_the_host() {
    let host = FakeHost::default();
    let actor = actor("human");
    let gate = gate(&host, &actor, false);
    let plan = plan();
    for id in [
        "0123456789abcdef0123456789abcdef",
        "apr_0",
        "apr_0123456789abcdef0123456789abcdeF",
        "apr_0123456789abcdef0123456789abcdef0",
    ] {
        assert_eq!(
            gate.consume(&plan, id).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    let invalid = Plan {
        kind: "Runs.deploy".into(),
        ..plan
    };
    assert_eq!(
        gate.request(&invalid, "Deploy").unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        gate.consume(&invalid, ID).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(host.calls.borrow().is_empty());
}

#[test]
fn consume_checks_the_matching_consumed_approval() {
    let plan = plan();
    let reply = json!({"type":"approval", "approval":{"id": ID, "decider":"human:cli", "state":"consumed"}});
    let host = FakeHost::replying(reply.clone());
    assert_eq!(
        gate(&host, &actor("human"), false)
            .consume(&plan, ID)
            .unwrap(),
        Approval {
            id: ID.into(),
            decider: "human:cli".into(),
        }
    );
    assert_eq!(
        *host.calls.borrow(),
        [json!({
            "type":"approval.consume", "id":ID, "kind":plan.kind,
            "subject":plan.subject, "subject_sha256":plan.digest(),
        })]
    );

    for (field, value) in [
        ("state", json!("approved")),
        ("id", json!("apr_00000000000000000000000000000000")),
        ("decider", Value::Null),
    ] {
        let mut reply = reply.clone();
        reply["approval"][field] = value;
        let host = FakeHost::replying(reply);
        assert_eq!(
            gate(&host, &actor("human"), false)
                .consume(&plan, ID)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn consume_surfaces_the_daemons_plan_mismatch() {
    let original = plan();
    let changed = Plan {
        fields: json!({"path":"/srv/other"}),
        ..original.clone()
    };
    let host = FakeHost::replying(json!({
        "type":"error", "code":"E_APPROVAL_CONFLICT", "message":"the action does not match the approval",
    }));
    let error = gate(&host, &actor("human"), false)
        .consume(&changed, ID)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "E_APPROVAL_CONFLICT: the action does not match the approval"
    );
    assert_eq!(host.calls.borrow()[0]["subject_sha256"], changed.digest());
    assert_ne!(host.calls.borrow()[0]["subject_sha256"], original.digest());
}
