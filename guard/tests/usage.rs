use std::fs;
use std::process::Command;

use oxidepm_adapter_guard::config::Config;
use oxidepm_core::{AppSpec, Runtime};
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env};
use oxidepm_time::{SignedDuration, Timestamp};
use serde_json::{json, Value};

#[test]
fn usage_config_accepts_percentages_and_names_errors() {
    Config::parse(
        "[usage.writer]\nnotify_levels = [50, 75, 90]\nstop_writers_level = 95.5\n\
         stop_writers_tag = 'agent:writer'\nreset_hour_utc = 0",
    )
    .unwrap();
    for config in [
        "usage = 1",
        "[usage.'bad name']",
        "[usage.writer]\nnotify_levels = [50, 50]",
        "[usage.writer]\nnotify_levels = [50.01]",
        "[usage.writer]\nnotify_levels = [-1]",
        "[usage.writer]\ncritical_level = 100.1",
        "[usage.writer]\ncritical_level = nan",
        "[usage.writer]\ncritical_level = '97'",
        "[usage.writer]\nstop_writers_level = 90",
        "[usage.writer]\nstop_writers_tag = 'bad tag'",
        "[usage.writer]\nstop_writers_level = 90\nstop_writers_tag = 'agent:-writer'",
        "[usage.writer]\nmargin_points = -1",
        "[usage.writer]\nstale_after_minutes = 0",
        "[usage.writer]\nreset_hour_utc = 24",
        "[usage.writer]\nreset_hour_utc = -1",
        "[usage.writer]\nunknown = true",
    ] {
        let error = Config::parse(config).unwrap_err().to_string();
        assert!(
            error.starts_with("E_GUARD_CONFIG_USAGE:"),
            "{config}: {error}"
        );
    }
}

#[test]
fn usage_needs_no_manifest_permissions() {
    let manifest: Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    let permissions = &manifest["permissions"];
    assert_eq!(permissions["network"], json!({"mode":"none"}));
    assert_eq!(permissions["spawn"], json!({"mode":"none"}));
    assert_eq!(
        permissions["fs"],
        json!({
            "read": [
                "$STATE", "/proc/loadavg", "/proc/meminfo", "/proc/pressure/cpu",
                "/proc/pressure/memory", "/proc/pressure/io", "/sys/fs/btrfs", "/sys/devices"
            ],
            "write": ["$STATE"]
        })
    );
}

const SETTINGS: &str = r#"
    [usage.writers]
    notify_levels = [50, 75, 90]
    stop_writers_level = 95.5
    stop_writers_tag = "build"

    [usage.checks]
    notify_levels = [75]
"#;

#[test]
fn records_one_batch_with_receive_times_and_publishes_the_usage_view() {
    let env = guard_env();
    let before = Timestamp::now();
    let result = guard(
        &env,
        &["guard", "usage", "set", "writers=97.1", "checks=12.3"],
    );
    let after = Timestamp::now();
    let usage = &result["usage"];
    assert_eq!(usage["meters"]["writers"]["level"], "critical");
    assert_eq!(
        usage["meters"]["writers"]["fired_levels"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(usage["meters"]["checks"]["fired_levels"], json!([]));
    let received: Timestamp =
        serde_json::from_value(usage["meters"]["writers"]["received_at"].clone()).unwrap();
    assert!((before..=after).contains(&received), "{received:?}");
    assert_eq!(usage["meters"]["checks"]["received_at"], json!(received));
    assert_eq!(usage["meters"]["writers"]["percent"], json!(97.1));
    assert_eq!(usage["meters"]["checks"]["percent"], json!(12.3));
    assert_eq!(usage["meters"]["checks"]["stale"], false);
    assert_eq!(usage["events"].as_array().unwrap().len(), 5);

    let plain = env.cli(&["guard", "usage", "show"]);
    assert_eq!(plain.code, 0, "{}", plain.all());
    assert!(plain.stdout.contains("writers 97.1%"), "{}", plain.all());
    assert!(plain.stdout.contains("critical"), "{}", plain.all());
    let shown = guard(&env, &["guard", "usage", "show", "--json"]);
    assert_eq!(shown["usage"]["events"], usage["events"]);
    let status = guard(&env, &["guard", "status"]);
    assert_eq!(status["usage"], status["public"]["usage"]);
    assert_eq!(status["usage"]["events"], usage["events"]);
    assert!(wait_for(10, || public_usage(&env)["events"] == usage["events"]));
    assert!(wait_for(10, || audit_notes(&env) == 4));
}

#[test]
fn rejects_bad_batches_and_requires_a_person_to_submit_readings() {
    let env = guard_env();
    let path = env.adapter_state_dir("guard").join("usage.json");
    for reading in [
        "writers=-0.1",
        "writers=100.1",
        "writers=90.01",
        "writers=90.00",
        "writers=NaN",
        "writers=inf",
        "writers=1e2",
        "writers=90.",
        "writers=",
        "bad label=90",
        "missing=90",
        "checks=80",
        "writers=87=88",
    ] {
        let failed = env.cli(&["guard", "usage", "set", "checks=12.3", reading]);
        assert_eq!(failed.code, 2, "{reading}: {}", failed.all());
        assert!(!path.exists(), "{reading} was saved");
    }
    let denied = Command::new(&core_bins().cli)
        .args(["guard", "usage", "set", "writers=100"])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env("OXIDEPM_ACTOR", "ai:builder")
        .current_dir(env.project())
        .output()
        .unwrap();
    let stderr = String::from_utf8(denied.stderr).unwrap();
    assert!(!denied.status.success());
    assert!(
        stderr.contains("ai:builder may not run the verb 'guard'"),
        "{stderr}"
    );
    assert!(!path.exists());
    assert_eq!(
        guard(&env, &["guard", "hold", "list"])["active_holds"],
        json!([])
    );
}

#[test]
fn previews_hold_creation_and_lift_without_committing_either() {
    let env = guard_env();
    let path = env.adapter_state_dir("guard").join("usage.json");
    let preview = guard(&env, &["--dry-run", "guard", "usage", "set", "writers=100"]);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["usage"]["meters"]["writers"]["level"], "critical");
    assert_eq!(
        preview["automatic_holds"][0]["owner"],
        json!({"class": "system", "label": "usage:writers"})
    );
    assert!(!path.exists());
    assert_eq!(
        guard(&env, &["guard", "hold", "list"])["active_holds"],
        json!([])
    );
    assert_eq!(audit_notes(&env), 0);

    set_writers(&env, "100");
    let before = fs::read(&path).unwrap();
    let preview = guard(&env, &["--dry-run", "guard", "usage", "set", "writers=90"]);
    assert_eq!(preview["automatic_holds"], json!([]));
    assert_eq!(preview["lifted_holds"][0]["tag"], "build");
    assert_eq!(
        guard(&env, &["guard", "hold", "list"])["active_holds"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn releases_a_waiting_app_and_leaves_a_rule_from_a_person_in_place() {
    let env = guard_env();
    let id = start_worker(&env);
    env.wait_running("worker");
    let stopped = env.cli(&["stop", "worker"]);
    assert_eq!(stopped.code, 0, "{}", stopped.all());
    assert!(env.wait_state("worker", "stopped"));

    let reading = set_writers(&env, "95.5");
    let reason = reading["automatic_holds"][0]["reason"].as_str().unwrap();
    assert!(wait_for(10, || app_status(&env, id)["hold_reason"] == reason));
    assert_eq!(start_worker(&env), id);
    let waiting = app_status(&env, id);
    assert_eq!(waiting["state"], "waiting", "{waiting}");
    assert!(waiting["pid"].is_null(), "{waiting}");

    // A reading at the lower edge retains the existing rule.
    set_writers(&env, "92.5");
    assert_eq!(app_status(&env, id)["hold_reason"], reason);
    set_writers(&env, "92.4");
    env.wait_running("worker");
    assert!(app_status(&env, id)["hold_reason"].is_null());

    set_writers(&env, "95.5");
    let expires = (Timestamp::now() + SignedDuration::from_hours(2)).rfc3339_plus00();
    let manual = guard(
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
    set_writers(&env, "92.4");
    let rules = guard(&env, &["guard", "hold", "list"]);
    assert_eq!(rules["active_holds"], json!([manual["hold"]]));
    assert!(wait_for(10, || app_status(&env, id)["hold_reason"] == "Maintenance"));
}

#[test]
fn restart_keeps_crossings_and_clears_a_meter_that_went_stale_offline() {
    let env = guard_env();
    let id = start_worker(&env);
    env.wait_running("worker");
    let first = set_writers(&env, "98");
    let reason = first["automatic_holds"][0]["reason"].as_str().unwrap();
    assert!(wait_for(10, || app_status(&env, id)["hold_reason"] == reason));

    let fingerprint = env.adapter_info()["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    let disable = || {
        let disabled = env.cli(&["adapter", "disable", "guard"]);
        assert_eq!(disabled.code, 0, "{}", disabled.all());
    };
    let enable = || {
        let enabled = env.cli(&["adapter", "enable", "guard", "--accept", &fingerprint]);
        assert_eq!(enabled.code, 0, "{}", enabled.all());
    };
    disable();
    enable();
    let repeated = set_writers(&env, "98");
    assert_eq!(repeated["new_events"], json!([]));
    assert_eq!(repeated["usage"]["events"], first["usage"]["events"]);

    disable();
    let path = env.adapter_state_dir("guard").join("usage.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["meters"]["writers"]["received_at"] =
        json!(Timestamp::now() - SignedDuration::from_mins(31));
    fs::write(path, serde_json::to_vec(&saved).unwrap()).unwrap();
    assert_eq!(app_status(&env, id)["hold_reason"], reason);
    enable();

    assert!(wait_for(10, || app_status(&env, id)["hold_reason"].is_null()));
    let shown = guard(&env, &["guard", "usage", "show"]);
    assert_eq!(shown["usage"]["meters"]["writers"]["stale"], true);
    assert_eq!(shown["usage"]["meters"]["writers"]["level"], "meter_stale");
    let events = shown["usage"]["events"].as_array().unwrap();
    assert_eq!(events.len(), 6);
    assert_eq!(events.last().unwrap()["level"], "meter_stale");
    assert_eq!(
        guard(&env, &["guard", "hold", "list"])["active_holds"],
        json!([])
    );
}

fn guard_env() -> Env {
    let mut env = Env::bare(&[]);
    fs::write(
        env.adapter_state_dir("guard").join("config.toml"),
        format!("hold_sync_interval_ms = 50\nsample_interval_seconds = 120\n{SETTINGS}"),
    )
    .unwrap();
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

fn guard(env: &Env, args: &[&str]) -> Value {
    let mut command = vec!["--json"];
    command.extend_from_slice(args);
    let output = env.cli(&command);
    assert_eq!(output.code, 0, "{}: {}", command.join(" "), output.all());
    let response: Value = serde_json::from_str(&output.stdout).unwrap();
    response["result"].clone()
}

fn set_writers(env: &Env, percent: &str) -> Value {
    guard(
        env,
        &["guard", "usage", "set", &format!("writers={percent}")],
    )
}

fn public_usage(env: &Env) -> Value {
    let path = env.adapter_state_dir("guard").join("status.v1.json");
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map_or(Value::Null, |status| status["usage"].clone())
}

fn audit_notes(env: &Env) -> usize {
    let path = oxidepm_core::Paths::new(&env.home).audit_log();
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["adapter"]["name"] == "guard" && entry["adapter"]["event"] == "note")
        .count()
}

fn start_worker(env: &Env) -> u32 {
    let mut spec = AppSpec::new(
        "worker".into(),
        Runtime::CMD,
        "/bin/sleep".into(),
        env.project(),
    );
    spec.args = vec!["60".into()];
    spec.tags = vec!["build".into()];
    spec.adapters.insert("guard".into(), json!({}));
    let reply = env.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(reply["type"], "started", "{reply}");
    serde_json::from_value(reply["id"].clone()).unwrap()
}

fn app_status(env: &Env, id: u32) -> Value {
    let output = env.cli(&["status", "--json"]);
    assert_eq!(output.code, 0, "{}", output.all());
    let status: Value = serde_json::from_str(&output.stdout).unwrap();
    status["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|app| app["id"] == id)
        .unwrap_or_else(|| panic!("app {id} not found: {status}"))
        .clone()
}
