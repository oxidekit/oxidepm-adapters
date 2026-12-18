use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use oxidepm_time::{SignedDuration, Timestamp};
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
use serde_json::{json, Value};

const ONE_POOL: &str = "[slot_rules.build]\nmin_slots = 1\nmax_slots = 1\n";

fn guard_env(extra: &str) -> Env {
    let mut env = Env::bare(&[]);
    fs::write(
        env.adapter_state_dir("guard").join("config.toml"),
        format!("sample_interval_seconds = 1\nhold_sync_interval_ms = 50\n{extra}\n[gate]\ntick_ms = 50\n"),
    )
    .unwrap();
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

fn gate(env: &Env, args: &[&str]) -> Run {
    let mut command = vec!["guard", "gate"];
    command.extend_from_slice(args);
    env.cli(&command)
}

fn acquire(env: &Env, project: &str, extra: &[&str]) -> Run {
    let mut args = vec!["acquire", "--project", project, "--class", "build"];
    args.extend_from_slice(extra);
    gate(env, &args)
}

fn field<'a>(text: &'a str, key: &str) -> &'a str {
    text.split_whitespace()
        .filter_map(|part| part.split_once('='))
        .find_map(|(name, value)| (name == key).then_some(value))
        .unwrap_or_else(|| panic!("missing {key} in {text:?}"))
}

fn ticket(run: &Run, code: i32) -> &str {
    assert_eq!(run.code, code, "{}", run.all());
    assert_eq!(run.stdout.lines().count(), 1, "{}", run.all());
    field(&run.stdout, "ticket")
}

fn state_path(env: &Env, name: &str) -> PathBuf {
    env.adapter_state_dir("guard").join(name)
}

fn status_text(env: &Env) -> String {
    fs::read_to_string(state_path(env, "gate.status.txt")).unwrap_or_default()
}

fn queue(env: &Env) -> Value {
    let run = gate(env, &["queue", "--json"]);
    assert_eq!(run.code, 0, "{}", run.all());
    let envelope: Value = serde_json::from_str(&run.stdout).unwrap();
    envelope["result"].clone()
}

fn assert_running(env: &Env, id: &str, deadline: Instant) {
    let prefix = format!("ticket={id} state=running ");
    loop {
        let text = status_text(env);
        assert!(Instant::now() < deadline, "{text}");
        if text.lines().any(|line| line.starts_with(&prefix)) {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn grants_a_free_slot_and_publishes_only_public_fields() {
    let env = guard_env(ONE_POOL);
    let grant = acquire(
        &env,
        "alpha",
        &[
            "--weight",
            "1",
            "--lane",
            "work",
            "--label",
            "private label",
            "--log",
            "/private/log",
        ],
    );
    let id = ticket(&grant, 0);
    assert_eq!(field(&grant.stdout, "state"), "granted");
    let lease: Timestamp = field(&grant.stdout, "lease_expires").parse().unwrap();
    assert!(lease > Timestamp::now());
    let line = status_text(&env);
    assert_eq!(field(&line, "state"), "running");
    assert_eq!(field(&line, "pool"), "build");
    assert_eq!(field(&line, "position"), "0");
    assert_eq!(field(&line, "reason"), "-");
    assert_eq!(
        field(&line, "lease_expires"),
        field(&grant.stdout, "lease_expires")
    );

    let public: Value =
        serde_json::from_slice(&fs::read(state_path(&env, "status.v1.json")).unwrap()).unwrap();
    assert_eq!(public["gate"]["queue"], json!([]));
    let running = &public["gate"]["running"][0];
    assert_eq!(running["ticket"], id);
    assert_eq!(running["project"], "alpha");
    assert_eq!(running["class"], "build");
    assert_eq!(running["weight"], 1);
    assert_eq!(running.as_object().unwrap().len(), 5);
    assert_eq!(
        public["slots"]["build"],
        json!({"limit":1,"in_use":1,"free":0,"waiting":0})
    );
}

#[test]
fn queues_when_full_and_promotes_after_release() {
    let env = guard_env(ONE_POOL);
    let first = acquire(&env, "alpha", &[]);
    let first = ticket(&first, 0);
    let second = acquire(&env, "beta", &[]);
    let second_id = ticket(&second, 10);
    assert_eq!(field(&second.stdout, "state"), "queued");
    assert_eq!(field(&second.stdout, "position"), "1");
    assert_eq!(field(&second.stdout, "reason"), "waiting_for_slots");
    let queued = queue(&env);
    assert_eq!(queued["queue"][0]["ticket"], second_id);
    assert_eq!(queued["queue"][0]["position"], 1);
    assert!(queued["queue"][0]["waited_seconds"].as_u64().is_some());
    let deadline = Instant::now() + Duration::from_millis(1500);
    let release = gate(&env, &["release", first, "--exit", "7"]);
    assert_eq!(release.code, 0, "{}", release.all());
    assert_running(&env, second_id, deadline);
}

#[test]
fn shares_slots_between_projects() {
    let env = guard_env("[slot_rules.build]\nmin_slots = 2\nmax_slots = 2\n");
    let first = acquire(&env, "alpha", &[]);
    let first = ticket(&first, 0);
    ticket(&acquire(&env, "alpha", &[]), 0);
    let older = acquire(&env, "alpha", &[]);
    let older = ticket(&older, 10);
    let other = acquire(&env, "beta", &[]);
    let other = ticket(&other, 10);

    let released = gate(&env, &["release", first]);
    assert_eq!(released.code, 0, "{}", released.all());
    let current = queue(&env);
    assert_eq!(current["queue"][0]["ticket"], older);
    assert_eq!(current["running"][1]["ticket"], other);
}

#[test]
fn honours_a_tag_hold_and_promotes_after_lift() {
    let env = guard_env(ONE_POOL);
    let expires = (Timestamp::now() + SignedDuration::from_hours(1)).rfc3339_plus00();
    let added = env.cli(&[
        "guard",
        "hold",
        "add",
        "build",
        "--reason",
        "Build maintenance",
        "--until",
        &expires,
    ]);
    assert_eq!(added.code, 0, "{}", added.all());
    let queued = acquire(&env, "alpha", &["--tag", "other", "--tag", "build"]);
    let id = ticket(&queued, 10);
    assert_eq!(field(&queued.stdout, "reason"), "held:_Build_maintenance");
    let deadline = Instant::now() + Duration::from_millis(1500);
    let lifted = env.cli(&["guard", "hold", "lift", "build"]);
    assert_eq!(lifted.code, 0, "{}", lifted.all());
    assert_running(&env, id, deadline);
}

#[test]
fn combined_freeze_blocks_a_free_pool() {
    let env = guard_env(&format!(
        "minimum_dwell_seconds = 1\n{ONE_POOL}\n[floors]\nram_available_min_bytes = 9223372036854775807\n"
    ));
    assert!(wait_for(6, || {
        fs::read(state_path(&env, "status.v1.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|status| status["state"] == "freeze")
    }));
    let queued = acquire(&env, "alpha", &[]);
    ticket(&queued, 10);
    assert_eq!(field(&queued.stdout, "reason"), "machine_frozen");
}

#[test]
fn renew_extends_a_lease_and_cancel_removes_a_waiter() {
    let env = guard_env(ONE_POOL);
    let granted = acquire(&env, "alpha", &["--lease", "10"]);
    let id = ticket(&granted, 0);
    let original: Timestamp = field(&granted.stdout, "lease_expires").parse().unwrap();
    let renewed = gate(&env, &["renew", id, "--lease", "40"]);
    assert_eq!(renewed.code, 0, "{}", renewed.all());
    let later: Timestamp = field(&renewed.stdout, "lease_expires").parse().unwrap();
    assert!(later >= original + SignedDuration::from_secs(30));

    let queued = acquire(&env, "beta", &[]);
    let queued = ticket(&queued, 10);
    let cancelled = gate(&env, &["cancel", queued]);
    assert_eq!(cancelled.code, 0, "{}", cancelled.all());
    assert_eq!(queue(&env)["queue"], json!([]));
    assert!(!status_text(&env).contains(queued));
}

#[test]
fn refuses_an_unknown_pool() {
    let env = guard_env(ONE_POOL);
    let refused = gate(
        &env,
        &["acquire", "--project", "alpha", "--class", "unknown"],
    );
    assert_eq!(refused.code, 2, "{}", refused.all());
    assert!(
        refused.stderr.contains("E_GUARD_GATE_POOL"),
        "{}",
        refused.all()
    );
}

#[test]
fn refuses_gate_calls_from_an_ai_actor() {
    let env = guard_env(ONE_POOL);
    let refused = Command::new(&core_bins().cli)
        .args([
            "guard",
            "gate",
            "acquire",
            "--project",
            "alpha",
            "--class",
            "build",
        ])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env("OXIDEPM_ACTOR", "ai:builder")
        .current_dir(env.project())
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    let error = String::from_utf8(refused.stderr).unwrap();
    assert!(
        error.contains("ai:builder may not run the verb 'guard'"),
        "{error}"
    );
    assert_eq!(queue(&env)["running"], json!([]));
}

#[test]
fn dry_run_acquire_and_release_leave_state_unchanged() {
    let env = guard_env(ONE_POOL);
    let path = state_path(&env, "gate.json");
    let preview = env.cli(&[
        "--dry-run",
        "guard",
        "gate",
        "acquire",
        "--project",
        "alpha",
        "--class",
        "build",
    ]);
    assert_eq!(preview.code, 0, "{}", preview.all());
    assert!(preview.stdout.contains("Would"));
    assert_eq!(queue(&env)["running"], json!([]));

    let granted = acquire(&env, "alpha", &[]);
    let id = ticket(&granted, 0);
    let before = fs::read(&path).unwrap();
    let preview = env.cli(&["--dry-run", "guard", "gate", "release", id, "--exit", "7"]);
    assert_eq!(preview.code, 0, "{}", preview.all());
    assert!(preview.stdout.contains("Would"));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(queue(&env)["running"][0]["ticket"], id);
    assert!(!state_path(&env, "jobs.jsonl").exists());
}

#[test]
fn restores_queue_order_and_live_deadline_after_restart() {
    let env = guard_env(ONE_POOL);
    let active = acquire(&env, "alpha", &["--lease", "90"]);
    let active_id = ticket(&active, 0);
    let second = acquire(&env, "beta", &[]);
    let second = ticket(&second, 10);
    let third = acquire(&env, "gamma", &[]);
    let third = ticket(&third, 10);
    let fingerprint = env.adapter_info()["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    let disabled = env.cli(&["adapter", "disable", "guard"]);
    assert_eq!(disabled.code, 0, "{}", disabled.all());
    let enabled = env.cli(&["adapter", "enable", "guard", "--accept", &fingerprint]);
    assert_eq!(enabled.code, 0, "{}", enabled.all());
    let restored = queue(&env);
    assert_eq!(restored["queue"][0]["ticket"], second);
    assert_eq!(restored["queue"][1]["ticket"], third);
    assert_eq!(restored["running"][0]["ticket"], active_id);
    let lease: Timestamp = field(&active.stdout, "lease_expires").parse().unwrap();
    assert_eq!(restored["running"][0]["lease_expires"], json!(lease));
}

#[test]
fn queued_replies_leave_invoke_slots_free() {
    let env = guard_env(ONE_POOL);
    ticket(&acquire(&env, "alpha", &[]), 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    for _ in 0..12 {
        let reply = acquire(&env, "beta", &[]);
        ticket(&reply, 10);
    }
    assert!(Instant::now() < deadline);
    assert!(wait_for(2, || status_text(&env).lines().count() == 13));
}
