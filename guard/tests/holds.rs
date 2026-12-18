use std::fs;
use std::io;
use std::process::Command;
use std::time::{Duration, Instant};

use oxidepm_adapter_guard::{floors::Snapshot, holds::HoldRule, state::State};
use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_core::fsutil::write_atomic;
use oxidepm_core::{AppSpec, Runtime};
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env};
use oxidepm_time::{Date, SignedDuration, Timestamp};
use serde_json::{json, Value};

fn hold() -> HoldRule {
    HoldRule {
        tag: "agent:x".into(),
        reason: "Waiting for maintenance".into(),
        owner: ActorView {
            class: "human".into(),
            label: "cli".into(),
        },
        expires_at: Date::from_ymd(2030, 1, 1)
            .unwrap()
            .at_midnight_utc()
            .unwrap(),
    }
}

#[test]
fn refuses_expiry_at_or_before_creation() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::open(dir.path()).unwrap();
    let file = dir.path().join("state.json");
    let before = fs::read(&file).unwrap();
    let hold = hold();

    for now in [
        hold.expires_at,
        hold.expires_at + SignedDuration::from_secs(1),
    ] {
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
    let now = hold.expires_at - SignedDuration::from_secs(1);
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
    let now = first_expiry - SignedDuration::from_secs(1);
    for sec in (0..70).rev() {
        let mut rule = hold.clone();
        rule.expires_at += SignedDuration::from_secs(sec);
        state.add_hold(dir.path(), rule, now).unwrap();
    }
    state
        .expire_holds(dir.path(), first_expiry + SignedDuration::from_secs(69))
        .unwrap();

    let file = dir.path().join("state.json");
    let bytes = fs::read(file).unwrap();
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["holds"]["active"], json!([]));
    let expired = saved["holds"]["expired"].as_array().unwrap();
    assert_eq!(expired.len(), 64);
    assert_eq!(
        expired[0]["expires_at"],
        json!(first_expiry + SignedDuration::from_secs(6))
    );
    assert_eq!(
        expired[63]["expires_at"],
        json!(first_expiry + SignedDuration::from_secs(69))
    );
}

#[test]
fn failed_hold_write_leaves_previous_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::open(dir.path()).unwrap();
    let file = dir.path().join("state.json");
    let before = fs::read(&file).unwrap();
    let hold = hold();
    let now = hold.expires_at - SignedDuration::from_secs(1);

    assert!(state.add_hold(&file, hold, now).is_err());
    assert!(state.active_holds(now).next().is_none());
    assert_eq!(fs::read(file).unwrap(), before);
}

#[test]
fn records_expiry_when_guard_starts() {
    let mut env = Env::bare(&[]);
    let state_file = env.adapter_state_dir("guard").join("state.json");
    let mut active = hold();
    active.expires_at = Timestamp::now() + SignedDuration::from_hours(1);
    let mut expired = hold();
    expired.expires_at = Timestamp::now() - SignedDuration::from_hours(1);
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
    rule.expires_at = Timestamp::now() + SignedDuration::from_hours(2 * 24);
    state
        .add_hold(&state_dir, rule.clone(), Timestamp::now())
        .unwrap();
    let info = env.adapter_info();
    let fingerprint = info["fingerprint"].as_str().unwrap();
    let enabled = env.cli(&["adapter", "enable", "guard", "--accept", fingerprint]);
    assert_eq!(enabled.code, 0, "{}", enabled.all());

    assert!(wait_for(5, || app_status(&env, id)["hold_reason"] == rule.reason));
    let app = app_status(&env, id);
    assert_eq!(app["pid"], pid, "{app}");
    let until: Timestamp = serde_json::from_value(app["hold_until"].clone()).unwrap();
    assert!(until > Timestamp::now() + SignedDuration::from_hours(23));
    assert!(until <= Timestamp::now() + SignedDuration::from_hours(24));
}

#[test]
fn hold_commands_report_rules_and_the_daemon_actor() {
    let env = guard_env("");
    let expires = (Timestamp::now() + SignedDuration::from_hours(1)).rfc3339_plus00();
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

#[test]
fn tagged_start_waits_until_lift_and_untagged_start_runs() {
    let env = guard_env("[tags]\nworker = ['agent:x']\n");
    let worker = start_app(&env, "worker", &[]);
    let plain = start_app(&env, "plain", &[]);
    stop_app(&env, "worker");
    stop_app(&env, "plain");
    add_rule(
        &env,
        "agent:x",
        "Maintenance",
        Timestamp::now() + SignedDuration::from_hours(1),
    );
    wait_for_hold(&env, worker, "Maintenance");

    assert_eq!(start_app(&env, "worker", &[]), worker);
    assert_eq!(start_app(&env, "plain", &[]), plain);
    let held = app_status(&env, worker);
    assert_eq!(held["state"], "waiting", "{held}");
    assert_eq!(held["hold_reason"], "Maintenance", "{held}");
    assert!(held["pid"].is_null(), "{held}");
    env.wait_running("plain");
    assert!(app_status(&env, plain)["hold_reason"].is_null());
    let status = guard_result(&env, &["guard", "status"]);
    let hold = &status["app_holds"][worker.to_string()];
    assert_eq!(hold["name"], "worker", "{status}");
    assert_eq!(hold["tag"], "agent:x", "{status}");
    let explain = env.cli(&["guard", "explain"]);
    assert_eq!(explain.code, 0, "{}", explain.all());
    assert!(
        explain.stdout.contains("app worker held for tag agent:x"),
        "{}",
        explain.all()
    );

    let deadline = Instant::now() + Duration::from_secs(1);
    guard_result(&env, &["guard", "hold", "lift", "agent:x"]);
    starts_before(&env, worker, deadline);
}

#[test]
fn waiting_start_runs_when_the_rule_expires() {
    let env = guard_env("");
    let id = start_app(&env, "worker", &["build"]);
    stop_app(&env, "worker");
    let deadline = Instant::now() + Duration::from_secs(5);
    let expires = Timestamp::now() + SignedDuration::from_secs(4);
    add_rule(&env, "build", "Maintenance", expires);
    wait_for_hold(&env, id, "Maintenance");
    assert_eq!(start_app(&env, "worker", &["build"]), id);
    let held = app_status(&env, id);
    assert_eq!(held["hold_until"], json!(expires), "{held}");
    assert_eq!(held["state"], "waiting", "{held}");

    starts_before(&env, id, deadline);
    assert_eq!(
        guard_result(&env, &["guard", "hold", "list"])["active_holds"],
        json!([])
    );
}

#[test]
fn reports_and_leaves_human_holds_alone() {
    let env = guard_env("");
    let existing = start_app(&env, "manual", &["build"]);
    let replaced = start_app(&env, "worker", &["build"]);
    set_human_hold(&env, existing);
    add_rule(
        &env,
        "build",
        "Maintenance",
        Timestamp::now() + SignedDuration::from_hours(1),
    );
    wait_for_hold(&env, replaced, "Maintenance");
    set_human_hold(&env, replaced);
    guard_result(&env, &["guard", "hold", "lift", "build"]);

    let mut status = Value::Null;
    assert!(
        wait_for(5, || {
            status = guard_result(&env, &["guard", "status"]);
            [existing, replaced].iter().all(|id| {
                status["hold_issues"][id.to_string()]["message"]
                    == "active hold belongs to another actor"
            })
        }),
        "{status}"
    );
    assert_eq!(status["app_holds"], json!({}), "{status}");
    for id in [existing, replaced] {
        let app = app_status(&env, id);
        assert_eq!(app["hold_reason"], "Human maintenance", "{app}");
        assert!(app["hold_until"].is_null(), "{app}");
    }
}

#[test]
fn restores_rules_and_holds_new_apps_after_a_restart() {
    let env = guard_env("");
    let worker = start_app(&env, "worker", &["build"]);
    add_rule(
        &env,
        "build",
        "Maintenance",
        Timestamp::now() + SignedDuration::from_hours(1),
    );
    wait_for_hold(&env, worker, "Maintenance");

    let fingerprint = env.adapter_info()["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    let disabled = env.cli(&["adapter", "disable", "guard"]);
    assert_eq!(disabled.code, 0, "{}", disabled.all());
    assert_eq!(app_status(&env, worker)["hold_reason"], "Maintenance");
    let enabled = env.cli(&["adapter", "enable", "guard", "--accept", &fingerprint]);
    assert_eq!(enabled.code, 0, "{}", enabled.all());
    let active = guard_result(&env, &["guard", "hold", "list"]);
    assert_eq!(active["active_holds"][0]["tag"], "build", "{active}");

    let later = start_app(&env, "later", &["build"]);
    wait_for_hold(&env, later, "Maintenance");
    guard_result(&env, &["guard", "hold", "lift", "build"]);
    assert!(wait_for(5, || [worker, later]
        .iter()
        .all(|id| app_status(&env, *id)["hold_reason"].is_null())));
}

#[test]
fn refuses_hold_changes_from_an_ai_actor() {
    let env = guard_env("");
    let expires = Timestamp::now() + SignedDuration::from_hours(1);
    add_rule(&env, "build", "Maintenance", expires);
    let expires = expires.rfc3339_plus00();
    for args in [
        vec![
            "guard",
            "hold",
            "add",
            "agent:builder",
            "--reason",
            "Maintenance",
            "--until",
            &expires,
        ],
        vec!["guard", "hold", "lift", "build"],
    ] {
        let output = Command::new(&core_bins().cli)
            .args(args)
            .env("HOME", &env.home)
            .env("OXIDEPM_HOME", &env.home)
            .env("OXIDEPM_ACTOR", "ai:builder")
            .current_dir(env.project())
            .output()
            .unwrap();
        let error = std::str::from_utf8(&output.stderr).unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(
            error.contains("ai:builder may not run the verb 'guard'"),
            "{error}"
        );
    }
    let active = guard_result(&env, &["guard", "hold", "list"]);
    assert_eq!(
        active["active_holds"].as_array().unwrap().len(),
        1,
        "{active}"
    );
    assert_eq!(active["active_holds"][0]["tag"], "build", "{active}");
}

#[test]
fn dry_run_leaves_rule_state_and_app_holds_unchanged() {
    let env = guard_env("");
    let worker = start_app(&env, "worker", &["build"]);
    let state_file = env.adapter_state_dir("guard").join("state.json");
    assert!(wait_for(5, || state_file.exists()));
    let before = fs::read(&state_file).unwrap();
    let expires = Timestamp::now() + SignedDuration::from_hours(1);
    let preview = guard_result(
        &env,
        &[
            "--dry-run",
            "guard",
            "hold",
            "add",
            "build",
            "--reason",
            "Maintenance",
            "--until",
            &expires.rfc3339_plus00(),
        ],
    );
    assert_eq!(preview["dry_run"], true, "{preview}");
    assert_eq!(fs::read(&state_file).unwrap(), before);
    assert_eq!(
        guard_result(&env, &["guard", "hold", "list"])["active_holds"],
        json!([])
    );
    assert!(app_status(&env, worker)["hold_reason"].is_null());

    add_rule(&env, "build", "Maintenance", expires);
    wait_for_hold(&env, worker, "Maintenance");
    let before = fs::read(&state_file).unwrap();
    let preview = guard_result(&env, &["--dry-run", "guard", "hold", "lift", "build"]);
    assert_eq!(preview["dry_run"], true, "{preview}");
    assert_eq!(preview["lifted"], 1, "{preview}");
    assert_eq!(fs::read(&state_file).unwrap(), before);
    assert_eq!(app_status(&env, worker)["hold_reason"], "Maintenance");
}

fn guard_env(extra_config: &str) -> Env {
    let mut env = Env::bare(&[]);
    fs::write(
        env.adapter_state_dir("guard").join("config.toml"),
        format!("hold_sync_interval_ms = 50\nsample_interval_seconds = 120\n{extra_config}"),
    )
    .unwrap();
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

fn add_rule(env: &Env, tag: &str, reason: &str, expires: Timestamp) {
    guard_result(
        env,
        &[
            "guard",
            "hold",
            "add",
            tag,
            "--reason",
            reason,
            "--until",
            &expires.rfc3339_plus00(),
        ],
    );
}

fn set_human_hold(env: &Env, id: u32) {
    let reply = env.rpc(
        json!({"type":"set_hold", "app":{"by":"id", "value":id}, "reason":"Human maintenance"}),
    );
    assert_eq!(reply["type"], "ok", "{reply}");
}

fn stop_app(env: &Env, name: &str) {
    env.wait_running(name);
    let stopped = env.cli(&["stop", name]);
    assert_eq!(stopped.code, 0, "{}", stopped.all());
    assert!(env.wait_state(name, "stopped"));
}

fn wait_for_hold(env: &Env, id: u32, reason: &str) {
    assert!(
        wait_for(5, || app_status(env, id)["hold_reason"] == reason),
        "{}",
        app_status(env, id)
    );
}

fn starts_before(env: &Env, id: u32, deadline: Instant) {
    loop {
        let app = app_status(env, id);
        assert!(
            Instant::now() < deadline,
            "app did not start in time: {app}"
        );
        if app["state"] == "running" && app["pid"].is_number() {
            assert!(app["hold_reason"].is_null(), "{app}");
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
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
