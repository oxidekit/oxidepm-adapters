use std::fs;

use oxidepm_core::{AppSpec, Runtime};
use oxidepm_runtime_testkit::{wait_for, Adapter, Env, Run};
use serde_json::{json, Value};

const POOL: &str = "[slot_rules.build]\nmin_slots = 1\nmax_slots = 1\n";
const UNTIL: &str = "2099-01-01T00:00:00Z";

fn fixture(config: &str) -> Env {
    let mut env = Env::bare(&[]);
    let state = env.adapter_state_dir("guard");
    let config = config.replace("$STATE", state.to_str().unwrap());
    fs::write(
        state.join("config.toml"),
        format!(
            "sample_interval_seconds = 1\nhold_sync_interval_ms = 50\nminimum_dwell_seconds = 1\n{config}\n[gate]\ntick_ms = 50\n"
        ),
    )
    .unwrap();
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

fn call(env: &Env, args: &[&str], code: i32) -> Run {
    let run = env.cli(args);
    assert_eq!(run.code, code, "{}", run.all());
    run
}

fn assert_lines(text: &str, expected: &[&str]) {
    for fragment in expected {
        assert!(text.contains(fragment), "missing {fragment:?} in {text:?}");
    }
}

fn add_hold(env: &Env, tag: &str) {
    call(
        env,
        &[
            "guard",
            "hold",
            "add",
            tag,
            "--reason",
            "Build maintenance",
            "--until",
            UNTIL,
        ],
        0,
    );
}

fn ticket(run: &Run) -> String {
    run.stdout
        .split_whitespace()
        .find_map(|field| field.strip_prefix("ticket="))
        .unwrap()
        .to_owned()
}

fn acquire(env: &Env, project: &str, extra: &[&str], code: i32) -> String {
    let mut args = vec![
        "guard",
        "gate",
        "acquire",
        "--project",
        project,
        "--class",
        "build",
    ];
    args.extend_from_slice(extra);
    ticket(&call(env, &args, code))
}

fn explain_ticket(env: &Env, id: &str, reason: &str, slots: &str, end: &str) {
    let result = call(env, &["guard", "explain", "--ticket", id], 0);
    assert_lines(
        &result.stdout,
        &[id, reason, "queue position 1", slots, end],
    );
}

fn wait_for_freeze(env: &Env) {
    let path = env.adapter_state_dir("guard").join("status.v1.json");
    assert!(wait_for(15, || {
        fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|status| status["state"] == "freeze")
    }));
}

#[test]
fn names_the_app_hold_rule_and_how_it_ends() {
    let env = fixture(POOL);
    let mut app = AppSpec::new(
        "worker".into(),
        Runtime::CMD,
        "/bin/sleep".into(),
        env.project(),
    );
    app.args = vec!["60".into()];
    app.tags = vec!["build".into()];
    app.adapters.insert("guard".into(), json!({}));
    let reply = env.rpc(json!({"type": "start", "spec": app}));
    assert_eq!(reply["type"], "started", "{reply}");
    add_hold(&env, "build");
    assert!(wait_for(10, || {
        let status = env.cli(&["guard", "status", "--json"]);
        serde_json::from_str::<Value>(&status.stdout)
            .ok()
            .and_then(|json| json["result"]["app_holds"].as_object().cloned())
            .is_some_and(|holds| holds.values().any(|hold| hold["name"] == "worker"))
    }));
    let result = call(&env, &["guard", "explain", "--app", "worker"], 0);
    assert_lines(
        &result.stdout,
        &[
            "App worker is held",
            "tag build",
            "owner class human",
            UNTIL,
            "Build maintenance",
            "hold lift build",
        ],
    );
}

#[test]
fn explains_an_app_waiting_through_its_startup_delay() {
    let env = fixture(POOL);
    let mut app = AppSpec::new(
        "worker".into(),
        Runtime::CMD,
        "/bin/sleep".into(),
        env.project(),
    )
    .with_args(vec!["60".into()]);
    app.startup_delay_ms = Some(30_000);
    app.adapters.insert("guard".into(), json!({}));
    let explanation = std::thread::scope(|scope| {
        let starting = scope.spawn(|| env.rpc(json!({"type": "start", "spec": app})));
        let waiting = wait_for(10, || {
            let status = env.rpc(json!({"type": "status_snapshot"}));
            status["apps"].as_array().is_some_and(|apps| {
                apps.iter()
                    .any(|app| app["name"] == "worker" && app["wait_reason"] == "Startup delay")
            })
        });
        let explanation = waiting.then(|| env.cli(&["guard", "explain", "--app", "worker"]));
        if waiting {
            call(&env, &["stop", "worker"], 0);
        }
        starting.join().unwrap();
        explanation.expect("the app entered its startup delay")
    });
    assert_eq!(explanation.code, 0, "{}", explanation.all());
    assert_lines(
        &explanation.stdout,
        &[
            "App worker is waiting",
            "Startup delay",
            "startup delay ends",
        ],
    );
}

#[test]
fn names_all_active_rules_for_a_tag() {
    let env = fixture(POOL);
    add_hold(&env, "build");
    add_hold(&env, "build");
    add_hold(&env, "other");
    let result = call(&env, &["guard", "explain", "--tag", "build"], 0);
    assert_eq!(result.stdout.matches("Build maintenance").count(), 2);
    assert_lines(
        &result.stdout,
        &["tag build", "owner class human", UNTIL, "hold lift build"],
    );
    assert!(!result.stdout.contains("other"));
}

#[test]
fn help_lists_the_advertised_commands() {
    let env = fixture(POOL);
    let manifest: Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    let summary = manifest["provides"]["verbs"][0]["args_summary"]
        .as_str()
        .unwrap();
    let help = call(&env, &["guard", "help"], 0);
    for name in [
        "status", "explain", "gate", "hold", "ledger", "space", "yield", "usage", "override",
    ] {
        assert!(summary.contains(name), "{summary}");
        assert!(
            help.stdout.contains(&format!("oxidepm guard {name}")),
            "{}",
            help.all()
        );
    }
    assert_lines(
        &help.stdout,
        &[
            "--app NAME",
            "gate queue",
            "ledger clean",
            "--dry-run",
            "10 for a queued acquire",
        ],
    );
}

#[test]
fn names_a_selector_that_does_not_match() {
    let env = fixture(POOL);
    for (flag, name, error) in [
        ("--app", "absent", "E_GUARD_APP_NOT_FOUND"),
        ("--ticket", "missing", "E_GUARD_TICKET_NOT_FOUND"),
        ("--tag", "unused", "E_GUARD_TAG_NOT_FOUND"),
    ] {
        let result = call(&env, &["guard", "explain", flag, name], 2);
        assert_lines(&result.all(), &[error, name]);
    }
    let result = call(
        &env,
        &["guard", "explain", "--tag", "unused", "--app", "absent"],
        2,
    );
    assert_lines(&result.all(), &["Usage", "--app", "--ticket", "--tag"]);
}

#[test]
fn explains_a_ticket_waiting_for_slots_and_a_running_ticket() {
    let env = fixture(POOL);
    let running = acquire(&env, "first", &[], 0);
    let queued = acquire(&env, "second", &[], 10);
    explain_ticket(
        &env,
        &queued,
        "waiting_for_slots",
        "0 slots free",
        "earlier eligible work",
    );
    let result = call(&env, &["guard", "explain", "--ticket", &running], 0);
    assert_lines(&result.stdout, &[&running, "is running", "lease expires"]);
}

#[test]
fn explains_a_ticket_blocked_by_a_hold() {
    let env = fixture(POOL);
    add_hold(&env, "build");
    let id = acquire(&env, "work", &["--tag", "build"], 10);
    explain_ticket(&env, &id, "held", "1 slot free", "hold lift build");
    let result = call(&env, &["guard", "explain", "--ticket", &id], 0);
    assert_lines(
        &result.stdout,
        &["tag build", "Build maintenance", "owner class human", UNTIL],
    );
}

#[test]
fn explains_a_ticket_blocked_by_machine_freeze() {
    let env = fixture(&format!(
        "[floors]\nram_available_min_bytes = 9223372036854775807\n{POOL}"
    ));
    wait_for_freeze(&env);
    let id = acquire(&env, "work", &[], 10);
    explain_ticket(
        &env,
        &id,
        "machine_frozen",
        "0 slots free",
        "machine freeze clears",
    );
}

#[test]
fn explains_a_ticket_blocked_by_a_disk_floor() {
    let env = fixture(&format!(
        "[mounts]\nscratch = '/proc/meminfo'\n[floors.disk_free_min_bytes]\nscratch = 1000\n[ledger.lanes.work]\nroots = ['$STATE']\nmount = 'scratch'\n{POOL}"
    ));
    wait_for_freeze(&env);
    let id = acquire(&env, "work", &["--lane", "work"], 10);
    explain_ticket(
        &env,
        &id,
        "disk_hard_floor_scratch",
        "0 slots free",
        "disk space recovers",
    );
}

#[test]
fn explains_a_ticket_blocked_by_a_yield() {
    let env = fixture(POOL);
    call(
        &env,
        &[
            "guard", "yield", "start", "priority", "--slots", "0", "--until", "done",
        ],
        0,
    );
    let id = acquire(&env, "work", &[], 10);
    explain_ticket(&env, &id, "yield_for_priority", "1 slot free", "yield ends");
}

#[test]
fn explains_a_ticket_blocked_by_a_mutex() {
    let env = fixture("[slot_rules.build]\nmin_slots = 2\nmax_slots = 2\n");
    let running = acquire(&env, "first", &["--mutex", "engine"], 0);
    let id = acquire(&env, "second", &["--mutex", "engine"], 10);
    explain_ticket(&env, &id, "mutex_engine_busy", "1 slot free", &running);
}

#[test]
fn explains_when_retry_backoff_ends() {
    let env = fixture(&format!(
        "{POOL}\n[retry.engine]\nmax_attempts = 3\nbackoff_seconds = 90\nbackoff_max_seconds = 90\njitter_percent = 0\n"
    ));
    let id = acquire(&env, "work", &["--retry", "engine"], 0);
    let retry = ticket(&call(
        &env,
        &["guard", "gate", "release", &id, "--exit", "2", "--conflict"],
        0,
    ));
    explain_ticket(
        &env,
        &retry,
        "retry_backoff",
        "1 slot free",
        "eligible again at",
    );
}
