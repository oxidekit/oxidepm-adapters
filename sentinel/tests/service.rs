use std::fs;

use oxidepm_core::{AppSpec, Runtime};
use oxidepm_runtime_testkit::{wait_for, Env};
use serde_json::{json, Value};

mod support;

use support::{install, result};

const CONFIG: &str = "poll_interval_secs = 60\ndebounce_ms = 100\nrate_limit_secs = 0\n";

fn setup() -> (Env, String) {
    install(CONFIG)
}

fn enable(env: &Env, fingerprint: &str) -> bool {
    support::enable(env, fingerprint, &[])
}

#[test]
fn a_running_app_past_its_output_threshold_has_one_stuck_item() {
    let (env, fingerprint) = install("poll_interval_secs = 1\ndebounce_ms = 0\n");
    if !enable(&env, &fingerprint) {
        return;
    }
    let mut spec = AppSpec::new(
        "silent-app".into(),
        Runtime::CMD,
        "/bin/sleep".into(),
        env.project(),
    );
    spec.args = vec!["60".into()];
    spec.adapters
        .insert("sentinel".into(), json!({"stuck_after_secs": 1}));
    let started = env.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(started["type"], "started", "{started}");
    env.wait_running("silent-app");
    assert!(wait_for(5, || {
        result(&env, &["items"]).is_some_and(|items| {
            items.as_array().unwrap().len() == 1 && items[0]["kind"] == "stuck"
        })
    }));
    let items = result(&env, &["items"]).unwrap();
    assert_eq!(items[0]["label"], "silent-app");
    assert!(items[0]["value"].as_u64().unwrap() >= 1);
    let evidence = items[0]["evidence_ids"][0].as_str().unwrap();
    assert!(evidence.starts_with("status:"), "{items}");
    let output = env.cli_raw(&["sentinel", "items"]);
    assert!(output.stdout.contains(evidence), "{}", output.all());

    let stopped = env.cli_raw(&["adapter", "disable", "sentinel"]);
    assert_eq!(stopped.code, 0, "{}", stopped.all());
    assert!(enable(&env, &fingerprint));
    let resumed = result(&env, &["items"]).unwrap();
    assert_eq!(resumed.as_array().unwrap().len(), 1);
    assert_eq!(resumed[0]["id"], items[0]["id"]);
    assert!(resumed[0]["last_seen"].as_u64() > items[0]["last_seen"].as_u64());
}

#[test]
fn host_probes_report_load_swap_disk_space_and_unavailable_readings() {
    let scratch = tempfile::tempdir().unwrap();
    let missing = scratch.path().join("missing");
    let config = format!(
        "debounce_ms = 0\n[rules.load]\nenabled = true\nthreshold = 1\n[rules.swap]\nenabled = true\nthreshold = 1\n\
         [rules.disk.mounts.\"/\"]\nthreshold = 9223372036854775807\n[rules.disk.mounts.\"{}\"]\n",
        missing.display()
    );
    let (env, fingerprint) = install(&config);
    if !enable(&env, &fingerprint) {
        return;
    }
    let items = result(&env, &["items"]).unwrap();
    let items = items.as_array().unwrap();
    // Load and swap appear only at or above their threshold, and never as unknown readings.
    assert!(
        items
            .iter()
            .filter(|item| item["kind"] == "load" || item["kind"] == "swap")
            .all(|item| item["value"].as_u64().is_some()),
        "{items:?}"
    );
    let item = |kind, subject: &str| {
        items
            .iter()
            .find(|item| item["kind"] == kind && item["subject"] == subject)
            .unwrap()
    };
    assert!(item("disk", "/")["value"].as_u64().is_some());
    let missing = item("disk", missing.to_str().unwrap());
    assert_eq!(missing["value"], "unknown");
    assert_eq!(missing["detail"], "NotFound");
    let output = env.cli_raw(&["sentinel", "items"]);
    assert!(
        output.stdout.contains("unknown (NotFound)"),
        "{}",
        output.all()
    );
    assert!(
        output
            .stdout
            .contains(missing["evidence_ids"][0].as_str().unwrap()),
        "{}",
        output.all()
    );
}

#[test]
fn live_log_access_is_listed_and_requires_consent() {
    let (env, fingerprint) = setup();
    let refused = env.cli_raw(&["adapter", "enable", "sentinel", "--yes"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(refused.all().contains("live app log"), "{}", refused.all());
    assert!(refused.all().contains(&fingerprint), "{}", refused.all());
    enable(&env, &fingerprint);
}

fn start_app(env: &Env, name: &str, script: &str, opted_in: bool) {
    start_app_with_options(env, name, script, opted_in.then(|| json!({})));
}

fn start_app_with_options(env: &Env, name: &str, script: &str, options: Option<Value>) {
    let mut spec = AppSpec::new(name.into(), Runtime::CMD, "/bin/sh".into(), env.project());
    spec.args = vec!["-c".into(), script.into()];
    spec.restart_policy.max_restarts = 1;
    spec.restart_policy.restart_delay_ms = 20;
    spec.restart_policy.max_restart_delay_ms = 50;
    if let Some(options) = options {
        spec.adapters.insert("sentinel".into(), options);
    }
    let started = env.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(started["type"], "started", "{started}");
}

#[test]
fn a_log_rule_holds_only_the_app_that_opted_in_to_logs() {
    let (env, fingerprint) = install(
        "[[log_rules]]\nname = 'queue'\nliteral = 'queue is full'\n\
         apps = ['subscribed', 'not-subscribed']\ncount = 1\nwindow_secs = 60\n\
         action = 'hold'\nhold_secs = 30\n",
    );
    if !enable(&env, &fingerprint) {
        return;
    }
    let script = "printf '%s\\n' 'queue is full'; exec sleep 60";
    start_app(&env, "not-subscribed", script, true);
    assert!(wait_for(5, || env
        .app_log("not-subscribed", "out")
        .contains("queue is full")));
    start_app_with_options(&env, "subscribed", script, Some(json!({"log_stream":true})));
    assert!(
        wait_for(10, || result(&env, &["items"]).is_some_and(|items| {
            items.as_array().unwrap().iter().any(|item| {
                item["kind"] == "log_pattern:queue"
                    && item["detail"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("Hold set until "))
            })
        })),
        "{}\n{}",
        env.cli_raw(&["sentinel", "items"]).all(),
        env.daemon_stderr()
    );
    let items = result(&env, &["items"]).unwrap();
    let items: Vec<_> = items
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "log_pattern:queue")
        .collect();
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["label"], "subscribed");
    assert!(items[0]["evidence_ids"][0]
        .as_str()
        .unwrap()
        .starts_with("log:"));
    let snapshot = env.rpc(json!({"type":"status_snapshot"}));
    for app in snapshot["apps"].as_array().unwrap() {
        assert_eq!(app["state"], "running", "{snapshot}");
        if app["name"] == "subscribed" {
            assert_eq!(
                app["hold_reason"], "Sentinel log rule matched",
                "{snapshot}"
            );
            assert!(app["hold_until"].is_string(), "{snapshot}");
        } else {
            assert!(app["hold_reason"].is_null(), "{snapshot}");
        }
    }
}

fn wait_for_crash_loop(env: &Env, name: &str) {
    assert!(env.wait_state(name, "errored"), "{:?}", env.app(name));
    let app = env.app(name).unwrap();
    assert!(
        app["state"]["last_error"]
            .as_str()
            .unwrap()
            .starts_with("crash loop: "),
        "{app}"
    );
}

#[test]
fn crash_loop_event_records_one_item_and_one_alert() {
    let (env, fingerprint) = setup();
    if !enable(&env, &fingerprint) {
        return;
    }
    start_app(&env, "untracked-app", "exit 1", false);
    wait_for_crash_loop(&env, "untracked-app");
    start_app(&env, "tracked-app", "exit 1", true);
    wait_for_crash_loop(&env, "tracked-app");
    assert!(
        wait_for(15, || {
            result(&env, &["sent"]).and_then(|value| value.as_array().map(|records| records.len()))
                == Some(1)
        }),
        "{}\n{}",
        env.cli_raw(&["sentinel", "sent"]).all(),
        env.daemon_stderr()
    );
    let items = result(&env, &["items"]).unwrap();
    assert_eq!(items.as_array().unwrap().len(), 1, "{items}");
    assert_eq!(items[0]["label"], "tracked-app");
    let id = items[0]["id"].as_str().unwrap();
    let sent = result(&env, &["sent"]).unwrap();
    assert_eq!(sent[0]["item"]["id"], id);
    assert_eq!(sent[0]["transition"], "NEW");
    assert_eq!(sent[0]["disposition"], "would_publish");
    assert!(sent[0]["item"]["evidence_ids"][0]
        .as_str()
        .unwrap()
        .starts_with("event:"));
    assert!(env
        .cli_raw(&["sentinel", "sent"])
        .stdout
        .contains("would publish"));

    let stopped = env.cli_raw(&["adapter", "disable", "sentinel"]);
    assert_eq!(stopped.code, 0, "{}", stopped.all());
    assert!(enable(&env, &fingerprint));
    assert_eq!(result(&env, &["sent"]).unwrap(), sent);
    assert_eq!(result(&env, &["items"]).unwrap()[0]["id"], id);

    let dry = env.cli_raw(&["--dry-run", "sentinel", "wrong", id]);
    assert_eq!(dry.code, 0, "{}", dry.all());
    assert_eq!(
        result(&env, &["items"]).unwrap()[0]["feedback"],
        Value::Null
    );
    assert_eq!(result(&env, &["wrong", id]).unwrap()["feedback"], "wrong");
    assert_eq!(result(&env, &["items"]).unwrap()[0]["feedback"], "wrong");
    assert_eq!(result(&env, &["sent"]).unwrap(), sent);

    let stopped = env.cli_raw(&["adapter", "disable", "sentinel"]);
    assert_eq!(stopped.code, 0, "{}", stopped.all());
    assert!(enable(&env, &fingerprint));
    assert_eq!(result(&env, &["items"]).unwrap()[0]["feedback"], "wrong");
    assert_eq!(result(&env, &["sent"]).unwrap(), sent);
}

#[test]
fn a_false_alarm_stays_quiet_when_the_same_app_crash_loops_again() {
    let (env, fingerprint) =
        install("poll_interval_secs = 3600\ndebounce_ms = 0\nrate_limit_secs = 0\n");
    if !support::enable(&env, &fingerprint, &["--level", "read"]) {
        return;
    }

    let crash = env.project().join("crash");
    fs::write(&crash, "").unwrap();
    let name = "repeating-worker";
    start_app(
        &env,
        name,
        "while [ ! -f crash ]; do sleep 0.05; done; exit 1",
        true,
    );
    wait_for_crash_loop(&env, name);
    assert!(wait_for(15, || result(&env, &["sent"])
        .is_some_and(|value| value[0]["transition"] == "NEW")));
    let sent = result(&env, &["sent"]).unwrap();
    let id = sent[0]["item"]["id"].as_str().unwrap();
    let state = env.adapter_state_dir("sentinel");
    let feedback = state.join("feedback.jsonl");
    let items = state.join("items.json");
    let checkpoint = fs::read(&items).unwrap();
    let stats = result(&env, &["stats"]).unwrap();
    let dry = env.cli_raw(&["--dry-run", "sentinel", "wrong", id, "test", "run"]);
    assert_eq!(dry.code, 0, "{}", dry.all());
    assert!(!feedback.exists());
    assert!(
        fs::read(items).unwrap() == checkpoint,
        "preview rewrote the checkpoint"
    );
    assert_eq!(result(&env, &["stats"]).unwrap(), stats);
    assert_eq!(
        result(&env, &["items"]).unwrap()[0]["feedback"],
        Value::Null
    );
    assert_eq!(
        result(&env, &["wrong", id, "test", "run"]).unwrap()["feedback"],
        "wrong"
    );
    let record: Value = serde_json::from_slice(&fs::read(feedback).unwrap()).unwrap();
    assert_eq!(record["item"], id);
    assert_eq!(record["subject"], name);
    assert_eq!(record["note"], "test run");

    fs::remove_file(&crash).unwrap();
    let restarted = env.cli_raw(&["restart", name]);
    assert_eq!(restarted.code, 0, "{}", restarted.all());
    assert!(env.wait_state(name, "running"));
    assert!(wait_for(15, || result(&env, &["items"])
        .is_some_and(|value| value.as_array().unwrap().is_empty())));

    fs::write(&crash, "").unwrap();
    wait_for_crash_loop(&env, name);
    assert!(wait_for(15, || result(&env, &["items"]).is_some_and(
        |value| value[0]["id"] == id && value[0]["feedback"] == "wrong"
    )));
    assert_eq!(result(&env, &["sent"]).unwrap(), sent);
    assert_eq!(
        result(&env, &["stats"]),
        Some(json!([{
            "kind": "crash_loop", "sent": 1, "resolved": 0, "wrong": 1, "wrong_rate": 100.0
        }]))
    );
    let stats = env.cli_raw(&["sentinel", "stats"]);
    assert_eq!(stats.code, 0, "{}", stats.all());
    assert!(stats.stdout.contains("100.0%"));
}

#[test]
fn status_discovers_an_existing_crash_loop_and_supports_manual_resolution() {
    let (env, fingerprint) = setup();
    if !enable(&env, &fingerprint) {
        return;
    }
    start_app(
        &env,
        "already-looping",
        "while [ ! -f crash ]; do sleep 0.05; done; exit 1",
        true,
    );
    env.wait_running("already-looping");
    let stopped = env.cli_raw(&["adapter", "disable", "sentinel"]);
    assert_eq!(stopped.code, 0, "{}", stopped.all());
    fs::write(env.project().join("crash"), "").unwrap();
    wait_for_crash_loop(&env, "already-looping");
    assert!(enable(&env, &fingerprint));
    assert!(wait_for(15, || result(&env, &["sent"])
        .is_some_and(|value| value[0]["transition"] == "NEW")));
    let sent = result(&env, &["sent"]).unwrap();
    assert!(sent[0]["item"]["evidence_ids"][0]
        .as_str()
        .unwrap()
        .starts_with("status:"));
    let id = sent[0]["item"]["id"].as_str().unwrap();
    assert_eq!(
        result(&env, &["resolve", id]).unwrap()["feedback"],
        "resolved"
    );
    let sent = result(&env, &["sent"]).unwrap();
    assert_eq!(sent.as_array().unwrap().len(), 2, "{sent}");
    assert_eq!(sent[1]["transition"], "RESOLVED");
    assert_eq!(result(&env, &["status"]).unwrap()["open_items"], 0);
    assert_eq!(env.cli_raw(&["sentinel", "resolve", "missing"]).code, 1);
}
