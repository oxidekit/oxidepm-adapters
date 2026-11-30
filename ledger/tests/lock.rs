#[path = "common/service.rs"]
mod service;

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use oxidepm_adapter_ledger::{Change, RowState, Store};
use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_runtime_testkit::Env;
use serde_json::{json, Value};

fn agent_rpc(env: &Env, request: Value) -> Value {
    let mut socket = UnixStream::connect(env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let envelope = json!({
        "protocol": 2,
        "request_id": "ledger",
        "actor": "ai:builder",
        "request": request,
    });
    writeln!(socket, "{envelope}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    serde_json::from_str::<Value>(&line).unwrap()["response"].clone()
}

#[test]
fn agent_socket_cannot_move_a_row() {
    let Some(env) = service::setup() else { return };
    let mut item = common::row("build", 1, 0, RowState::Open);
    item.locked = true;
    let baseline = serde_json::to_string(&item).unwrap();
    service::result(service::invoke(&env, &[], &["add", "release", &baseline]));

    item.steps = 1;
    common::add_gate(&mut item, "build");
    let response = agent_rpc(
        &env,
        json!({
            "type": "adapter", "op": "invoke", "verb": "ledger",
            "cwd": env.project(), "argv": ["set", "release", serde_json::to_string(&item).unwrap()],
        }),
    );
    assert_eq!(response["code"], "E_POLICY_DENIED", "{response}");
    let current = service::result(service::invoke(&env, &[], &["show", "release"]));
    assert_eq!(current["rows"][0]["steps"], 0);
    let history = service::result(service::invoke(&env, &[], &["history", "release"]));
    assert_eq!(history["records"].as_array().unwrap().len(), 1);
}

#[test]
fn locked_rows_require_a_human_for_changes_and_undo() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    let human = ActorView {
        class: "human".into(),
        label: "operator".into(),
    };
    let agent = ActorView {
        class: "ai".into(),
        label: "builder".into(),
    };
    let mut item = common::row("build", 1, 0, RowState::Open);
    item.locked = true;
    item.updated_by = "human:operator".into();
    let denied = store
        .change_as(Change::Add(item.clone()), false, &agent)
        .unwrap_err();
    assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
    store
        .change_as(Change::Add(item.clone()), false, &human)
        .unwrap();

    item.locked = false;
    for change in [Change::Set(item.clone()), Change::Undo(item.id.clone())] {
        let denied = store.change_as(change, false, &agent).unwrap_err();
        assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
    }
    assert_eq!(store.read().unwrap().snapshot.history_len, 1);

    store
        .change_as(Change::Set(item.clone()), false, &human)
        .unwrap();
    let denied = store
        .change_as(Change::Undo(item.id.clone()), true, &agent)
        .unwrap_err();
    assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
    store
        .change_as(Change::Undo(item.id.clone()), false, &human)
        .unwrap();
    assert!(store.read().unwrap().snapshot.rows[&item.id].locked);
}
