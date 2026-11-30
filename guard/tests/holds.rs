use std::fs;
use std::io;

use chrono::{TimeDelta, TimeZone, Utc};
use oxidepm_adapter_guard::{floors::Snapshot, holds::HoldRule, state::State};
use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_core::fsutil::write_atomic;
use oxidepm_core::{AppSpec, Runtime};
use oxidepm_runtime_testkit::{wait_for, Adapter, Env};
use serde_json::{json, Value};

fn hold() -> HoldRule {
    HoldRule {
        tag: "agent:x".into(),
        reason: "Waiting for maintenance".into(),
        owner: ActorView {
            class: "human".into(),
            label: "cli".into(),
        },
        expires_at: Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap(),
    }
}

#[test]
fn refuses_expiry_at_or_before_creation() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::open(dir.path()).unwrap();
    let file = dir.path().join("state.json");
    let before = fs::read(&file).unwrap();
    let hold = hold();

    for now in [hold.expires_at, hold.expires_at + TimeDelta::seconds(1)] {
        let error = state.add_hold(dir.path(), hold.clone(), now).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("expiry must be in the future"));
    }
    assert_eq!(fs::read(file).unwrap(), before);
}

#[test]
fn holds_survive_reopening_and_resource_updates() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::open(dir.path()).unwrap();
    let hold = hold();
    let now = hold.expires_at - TimeDelta::seconds(1);
    state.add_hold(dir.path(), hold.clone(), now).unwrap();

    let mut state = State::open(dir.path()).unwrap();
    let snapshot: Snapshot =
        serde_json::from_value(json!({ "state": "freeze", "metrics": {} })).unwrap();
    state.save(dir.path(), snapshot.clone()).unwrap();
    let reopened = State::open(dir.path()).unwrap();
    assert_eq!(reopened.snapshot(), snapshot);
    assert_eq!(reopened.active_holds(now).collect::<Vec<_>>(), [&hold]);
    assert!(reopened.active_holds(hold.expires_at).next().is_none());
}

#[test]
fn keeps_only_the_latest_expiries() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::open(dir.path()).unwrap();
    let hold = hold();
    let first_expiry = hold.expires_at;
    let now = first_expiry - TimeDelta::seconds(1);
    for sec in (0..70).rev() {
        let mut rule = hold.clone();
        rule.expires_at += TimeDelta::seconds(sec);
        state.add_hold(dir.path(), rule, now).unwrap();
    }
    state
        .expire_holds(dir.path(), first_expiry + TimeDelta::seconds(69))
        .unwrap();

    let file = dir.path().join("state.json");
    let bytes = fs::read(file).unwrap();
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["holds"]["active"], json!([]));
    let expired = saved["holds"]["expired"].as_array().unwrap();
    assert_eq!(expired.len(), 64);
    assert_eq!(
        expired[0]["expires_at"],
        json!(first_expiry + TimeDelta::seconds(6))
    );
    assert_eq!(
        expired[63]["expires_at"],
        json!(first_expiry + TimeDelta::seconds(69))
    );
}

#[test]
fn failed_hold_write_leaves_previous_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::open(dir.path()).unwrap();
    let file = dir.path().join("state.json");
    let before = fs::read(&file).unwrap();
    let hold = hold();
    let now = hold.expires_at - TimeDelta::seconds(1);

    assert!(state.add_hold(&file, hold, now).is_err());
    assert!(state.active_holds(now).next().is_none());
    assert_eq!(fs::read(file).unwrap(), before);
}

#[test]
fn records_expiry_when_guard_starts() {
    let mut env = Env::bare(&[]);
    let state_file = env.adapter_state_dir("guard").join("state.json");
    let mut active = hold();
    active.expires_at = Utc::now() + TimeDelta::hours(1);
    let mut expired = hold();
    expired.expires_at = Utc::now() - TimeDelta::hours(1);
    let state = json!({
        "schema_version": 2,
        "snapshot": { "state": "ok", "metrics": {} },
        "holds": { "active": [expired, active] }
    });
    write_atomic(&state_file, &serde_json::to_vec(&state).unwrap(), true).unwrap();

    let package = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    );
    env.install(&package);

    let mut saved = Value::Null;
    assert!(
        wait_for(5, || {
            saved = serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
            saved["holds"]["expired"] == json!([expired])
        }),
        "{saved}"
    );
    assert_eq!(saved["holds"]["active"], json!([active]));

    let info = env.adapter_info();
    let fingerprint = info["fingerprint"].as_str().unwrap();
    let disabled = env.cli(&["adapter", "disable", "guard"]);
    assert_eq!(disabled.code, 0, "{}", disabled.all());
    let enabled = env.cli(&["adapter", "enable", "guard", "--accept", fingerprint]);
    assert_eq!(enabled.code, 0, "{}", enabled.all());
    assert!(wait_for(5, || env.adapter_info()["state"] == "ready"));
    let reopened: Value = serde_json::from_slice(&fs::read(state_file).unwrap()).unwrap();
    assert_eq!(reopened["holds"], saved["holds"]);
}

#[test]
fn applies_saved_rules_to_registered_apps() {
    let env = Env::new(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    let id = start_app(&env, "worker", &["build"]);
    let pid = env.wait_running("worker");
    let disabled = env.cli(&["adapter", "disable", "guard"]);
    assert_eq!(disabled.code, 0, "{}", disabled.all());
    let state_dir = env.adapter_state_dir("guard");
    let mut state = State::open(&state_dir).unwrap();
    let mut rule = hold();
    rule.tag = "build".into();
    rule.expires_at = Utc::now() + TimeDelta::days(2);
    state
        .add_hold(&state_dir, rule.clone(), Utc::now())
        .unwrap();
    let info = env.adapter_info();
    let fingerprint = info["fingerprint"].as_str().unwrap();
    let enabled = env.cli(&["adapter", "enable", "guard", "--accept", fingerprint]);
    assert_eq!(enabled.code, 0, "{}", enabled.all());

    assert!(wait_for(5, || app_status(&env, id)["hold_reason"] == rule.reason));
    let app = app_status(&env, id);
    assert_eq!(app["pid"], pid, "{app}");
    let until: chrono::DateTime<Utc> = serde_json::from_value(app["hold_until"].clone()).unwrap();
    assert!(until > Utc::now() + TimeDelta::hours(23));
    assert!(until <= Utc::now() + TimeDelta::hours(24));
}

#[test]
fn hold_commands_report_rules_and_the_daemon_actor() {
    let env = guard_env();
    let expires = (Utc::now() + TimeDelta::hours(1)).to_rfc3339();
    let bad = env.cli(&[
        "guard",
        "hold",
        "add",
        "build",
        "--reason",
        "Maintenance",
        "--until",
        &expires,
        "--actor",
        "human:someone-else",
    ]);
    assert_ne!(bad.code, 0, "{}", bad.all());
    assert_eq!(
        guard_result(&env, &["guard", "hold", "list"])["active_holds"],
        json!([])
    );

    let added = guard_result(
        &env,
        &[
            "guard",
            "hold",
            "add",
            "build",
            "--reason",
            "Maintenance",
            "--until",
            &expires,
        ],
    );
    assert_eq!(
        added["hold"]["owner"],
        json!({"class":"human", "label":"cli"})
    );
    let list = guard_result(&env, &["guard", "hold", "list"]);
    assert_eq!(list["active_holds"], json!([added["hold"]]));
    assert_eq!(
        guard_result(&env, &["guard", "status"])["active_holds"],
        list["active_holds"]
    );
    let explain = env.cli(&["guard", "explain"]);
    assert_eq!(explain.code, 0, "{}", explain.all());
    assert!(explain.stdout.contains("build") && explain.stdout.contains("Maintenance"));

    let lifted = guard_result(&env, &["guard", "hold", "lift", "build"]);
    assert_eq!(lifted["lifted"], 1);
    assert_eq!(
        guard_result(&env, &["guard", "hold", "list"])["active_holds"],
        json!([])
    );
}

fn guard_env() -> Env {
    let mut env = Env::bare(&[]);
    fs::write(
        env.adapter_state_dir("guard").join("config.toml"),
        "hold_sync_interval_ms = 50\n",
    )
    .unwrap();
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

fn guard_result(env: &Env, args: &[&str]) -> Value {
    let mut command = vec!["--json"];
    command.extend_from_slice(args);
    let output = env.cli(&command);
    assert_eq!(output.code, 0, "{}", output.all());
    let response: Value = serde_json::from_str(&output.stdout).unwrap();
    response["result"].clone()
}

fn start_app(env: &Env, name: &str, tags: &[&str]) -> u32 {
    let mut spec = AppSpec::new(
        name.into(),
        Runtime::CMD,
        "/bin/sleep".into(),
        env.project(),
    );
    spec.args = vec!["60".into()];
    spec.tags = tags.iter().map(|tag| (*tag).into()).collect();
    spec.adapters.insert("guard".into(), json!({}));
    let reply = env.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(reply["type"], "started", "{reply}");
    serde_json::from_value(reply["id"].clone()).unwrap()
}

fn app_status(env: &Env, id: u32) -> Value {
    let output = env.cli(&["status", "--json"]);
    assert_eq!(output.code, 0, "{}", output.all());
    let response: Value = serde_json::from_str(&output.stdout).unwrap();
    response["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|app| app["id"] == id)
        .unwrap_or_else(|| panic!("app {id} not found: {response}"))
        .clone()
}
