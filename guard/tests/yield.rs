use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use oxidepm_time::{SignedDuration, Timestamp};
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
use serde_json::{json, Value};

fn guard_env() -> Env {
    let mut env = Env::bare(&[]);
    fs::write(
        state_path(&env, "config.toml"),
        r#"
        sample_interval_seconds = 1
        hold_sync_interval_ms = 50

        [slot_rules.build]
        min_slots = 4
        max_slots = 4

        [slot_rules.check]
        min_slots = 2
        max_slots = 2

        [gate]
        tick_ms = 50
        "#,
    )
    .unwrap();
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

fn state_path(env: &Env, name: &str) -> PathBuf {
    env.adapter_state_dir("guard").join(name)
}

fn yield_command(env: &Env, args: &[&str]) -> Run {
    let mut command = vec!["guard", "yield"];
    command.extend_from_slice(args);
    env.cli(&command)
}

fn start(env: &Env, project: &str, slots: &str, until: &[&str]) {
    let mut args = vec!["start", project, "--slots", slots];
    args.extend_from_slice(until);
    let run = yield_command(env, &args);
    assert_eq!(run.code, 0, "{}", run.all());
}

fn result(run: Run, code: i32) -> Value {
    assert_eq!(run.code, code, "{}", run.all());
    let envelope: Value = serde_json::from_str(&run.stdout).unwrap();
    envelope["result"].clone()
}

fn acquire(env: &Env, project: &str, pool: &str, weight: &str, code: i32) -> Value {
    result(
        env.cli(&[
            "--json",
            "guard",
            "gate",
            "acquire",
            "--project",
            project,
            "--class",
            pool,
            "--weight",
            weight,
        ]),
        code,
    )
}

fn ticket(reply: &Value) -> &str {
    reply["ticket"].as_str().unwrap()
}

fn queue(env: &Env) -> Value {
    result(env.cli(&["--json", "guard", "gate", "queue"]), 0)
}

fn list(env: &Env) -> Value {
    result(env.cli(&["--json", "guard", "yield", "list"]), 0)["yields"].clone()
}

fn public(env: &Env) -> Value {
    match fs::read(state_path(env, "status.v1.json")) {
        Ok(data) => serde_json::from_slice(&data).unwrap(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(error) => panic!("{error}"),
    }
}

fn release(env: &Env, reply: &Value) {
    let run = env.cli(&["guard", "gate", "release", ticket(reply)]);
    assert_eq!(run.code, 0, "{}", run.all());
}

fn disable(env: &Env) {
    let run = env.cli(&["adapter", "disable", "guard"]);
    assert_eq!(run.code, 0, "{}", run.all());
}

fn enable(env: &Env) {
    let info = env.adapter_info();
    let fingerprint = info["fingerprint"].as_str().unwrap();
    let run = env.cli(&["adapter", "enable", "guard", "--accept", fingerprint]);
    assert_eq!(run.code, 0, "{}", run.all());
}

#[test]
fn turning_yield_off_restores_the_grant_timeline() {
    fn timeline(env: &Env, with_yield: bool) -> Vec<Value> {
        let first = acquire(env, "batch", "build", "2", 0);
        if with_yield {
            start(env, "priority", "0", &[]);
            let held = acquire(env, "batch", "check", "1", 10);
            assert_eq!(held["reason"], "yield_for_priority");
            let off = yield_command(env, &["off"]);
            assert_eq!(off.code, 0, "{}", off.all());
        } else {
            acquire(env, "batch", "check", "1", 0);
        }
        assert!(wait_for(5, || queue(env)["running"]
            .as_array()
            .unwrap()
            .len()
            == 2));
        let waiting = acquire(env, "other", "build", "3", 10);
        assert_eq!(waiting["reason"], "waiting_for_slots");

        let phases = |status: Value| {
            status["running"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| json!([entry["project"], entry["class"], entry["weight"]]))
                .collect::<Vec<_>>()
        };
        let before_release = phases(queue(env));
        release(env, &first);
        let after_release = phases(queue(env));
        vec![json!(before_release), json!(after_release)]
    }

    let env = guard_env();
    let with_yield = timeline(&env, true);
    drop(env);
    let env = guard_env();
    assert_eq!(with_yield, timeline(&env, false));
}

#[test]
fn overlapping_yields_use_the_stricter_cross_pool_cap() {
    let env = guard_env();
    start(&env, "alpha", "1", &[]);
    start(&env, "beta", "3", &[]);
    let first = acquire(&env, "batch", "build", "1", 0);
    let second = acquire(&env, "batch", "check", "2", 10);
    assert_eq!(second["reason"], "yield_for_alpha");
    acquire(&env, "beta", "build", "2", 10);

    let off = yield_command(&env, &["off", "alpha"]);
    assert_eq!(off.code, 0, "{}", off.all());
    assert_eq!(list(&env)[0]["project"], "beta");
    assert!(wait_for(5, || {
        let running = queue(&env)["running"].as_array().unwrap().clone();
        [ticket(&first), ticket(&second)]
            .iter()
            .all(|id| running.iter().any(|entry| entry["ticket"] == *id))
    }));
    assert_eq!(
        acquire(&env, "batch", "check", "1", 10)["reason"],
        "yield_for_beta"
    );
    let off = yield_command(&env, &["off", "beta"]);
    assert_eq!(off.code, 0, "{}", off.all());
    assert_eq!(queue(&env)["queue"][0]["reason"], "waiting_for_slots");
    release(&env, &second);
    assert!(wait_for(5, || queue(&env)["queue"] == json!([])));
}

#[test]
fn running_leases_remain_live_and_priority_waiters_go_first() {
    let env = guard_env();
    let active = acquire(&env, "batch", "build", "4", 0);
    let ordinary = acquire(&env, "background", "build", "4", 10);
    let priority = acquire(&env, "priority", "build", "4", 10);
    start(&env, "priority", "4", &[]);
    assert_eq!(queue(&env)["running"][0]["ticket"], ticket(&active));
    assert_eq!(
        queue(&env)["running"][0]["lease_expires"],
        active["lease_expires"]
    );

    release(&env, &active);
    let state = queue(&env);
    assert_eq!(state["running"][0]["ticket"], ticket(&priority));
    assert_eq!(state["queue"][0]["ticket"], ticket(&ordinary));
}

#[test]
fn restart_keeps_a_live_yield_and_drops_an_elapsed_one() {
    let env = guard_env();
    start(&env, "priority", "0", &[]);
    let file = state_path(&env, "yield.json");
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let before = list(&env);
    let started: Timestamp = before[0]["started_at"].as_str().unwrap().parse().unwrap();
    let until: Timestamp = before[0]["until"]["at"].as_str().unwrap().parse().unwrap();
    assert_eq!(until - started, SignedDuration::from_hours(4));
    assert!(wait_for(5, || public(&env)["yields"][0]["project"] == "priority"));
    assert!(public(&env)["yields"][0].get("owner").is_none());
    let status = result(env.cli(&["--json", "guard", "status"]), 0);
    assert_eq!(status["public"]["yields"], public(&env)["yields"]);

    disable(&env);
    enable(&env);
    assert_eq!(list(&env), before);
    let held = acquire(&env, "batch", "build", "1", 10);
    assert_eq!(held["reason"], "yield_for_priority");

    disable(&env);
    let mut stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    stored["yields"][0]["started_at"] = json!("2000-01-01T00:00:00Z");
    stored["yields"][0]["until"]["at"] = json!("2000-01-01T04:00:00Z");
    fs::write(file, serde_json::to_vec(&stored).unwrap()).unwrap();
    enable(&env);
    assert_eq!(list(&env), json!([]));
    assert_eq!(queue(&env)["running"][0]["ticket"], ticket(&held));
}

#[test]
fn restart_ends_a_done_yield_after_the_idle_grace() {
    let env = guard_env();
    start(&env, "priority", "0", &["--until", "done"]);
    let live = acquire(&env, "priority", "build", "1", 0);
    let held = acquire(&env, "batch", "build", "1", 10);
    release(&env, &live);
    assert_eq!(
        list(&env)[0]["until"],
        json!({"done": {"grace_seconds": 60}})
    );

    // Put both saved timestamps in the past without waiting out the grace period.
    disable(&env);
    let file = state_path(&env, "gate.json");
    let mut gate: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert!(gate["yield_idle_since"]["priority"].is_string());
    assert_eq!(gate["pending_history"], Value::Null);
    let now = Timestamp::now();
    gate["yield_idle_since"]["priority"] = json!(now - SignedDuration::from_mins(2));
    fs::write(file, serde_json::to_vec(&gate).unwrap()).unwrap();
    let file = state_path(&env, "yield.json");
    let mut yields: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    yields["yields"][0]["started_at"] = json!(now - SignedDuration::from_mins(3));
    fs::write(file, serde_json::to_vec(&yields).unwrap()).unwrap();

    enable(&env);
    assert_eq!(list(&env), json!([]));
    assert_eq!(queue(&env)["running"][0]["ticket"], ticket(&held));
}

#[test]
fn damaged_yield_state_is_recovered_without_holding_work() {
    let env = guard_env();
    start(&env, "priority", "0", &[]);
    disable(&env);
    let broken = b"{\"yields\":";
    fs::write(state_path(&env, "yield.json"), broken).unwrap();
    enable(&env);
    assert_eq!(list(&env), json!([]));
    assert_eq!(
        fs::read(state_path(&env, "yield.json.bad")).unwrap(),
        broken
    );
    acquire(&env, "batch", "build", "1", 0);
}

#[test]
fn dry_run_previews_without_changing_the_overlay() {
    let env = guard_env();
    let file = state_path(&env, "yield.json");
    let preview = env.cli(&[
        "--dry-run",
        "guard",
        "yield",
        "start",
        "priority",
        "--slots",
        "0",
    ]);
    assert_eq!(preview.code, 0, "{}", preview.all());
    assert!(preview.stdout.contains("Would"));
    assert!(!file.exists());
    assert_eq!(list(&env), json!([]));
    acquire(&env, "batch", "build", "1", 0);

    start(&env, "priority", "0", &["--until", "done"]);
    let before = fs::read(&file).unwrap();
    let gate_path = state_path(&env, "gate.json");
    let before_gate = fs::read(&gate_path).unwrap();
    let live = list(&env);
    let preview = env.cli(&["--dry-run", "guard", "yield", "off", "priority"]);
    assert_eq!(preview.code, 0, "{}", preview.all());
    assert!(preview.stdout.contains("Would"));
    let preview_list = result(
        env.cli(&["--dry-run", "--json", "guard", "yield", "list"]),
        0,
    );
    assert_eq!(preview_list["yields"], live);
    assert_eq!(preview_list["dry_run"], true);
    assert_eq!(fs::read(&file).unwrap(), before);
    assert_eq!(fs::read(&gate_path).unwrap(), before_gate);
    assert_eq!(list(&env), live);
    assert_eq!(
        acquire(&env, "batch", "check", "1", 10)["reason"],
        "yield_for_priority"
    );
}

#[test]
fn refuses_yield_changes_from_a_non_human_actor() {
    let env = guard_env();
    let refused = Command::new(&core_bins().cli)
        .args(["guard", "yield", "start", "priority", "--slots", "0"])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env("OXIDEPM_ACTOR", "ai:builder")
        .current_dir(env.project())
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert!(stderr.contains("may not run the verb 'guard'"), "{stderr}");
    assert!(!state_path(&env, "yield.json").exists());
}

#[test]
fn invalid_yield_arguments_return_usage_errors() {
    let env = guard_env();
    for (args, message) in [
        (&["start", "priority"][..], "Usage:"),
        (&["start", "priority", "--slots", "-1"], "--slots"),
        (&["start", "not a project", "--slots", "1"], "project"),
        (
            &["start", "priority", "--slots", "1", "--until", "soon"],
            "RFC3339",
        ),
        (
            &[
                "start",
                "priority",
                "--slots",
                "1",
                "--until",
                "2000-01-01T00:00:00Z",
            ],
            "future",
        ),
        (
            &[
                "start",
                "priority",
                "--slots",
                "1",
                "--until",
                "2099-01-01T00:00:00Z",
            ],
            "24 hours",
        ),
    ] {
        let run = yield_command(&env, args);
        assert_eq!(run.code, 2, "{}", run.all());
        assert!(run.stderr.contains(message), "{}", run.all());
    }
    assert!(!state_path(&env, "yield.json").exists());
}
