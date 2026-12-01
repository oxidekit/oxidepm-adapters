use std::fs;

use oxidepm_runtime_testkit::{wait_for, Adapter, Env, Run};
use serde_json::Value;

fn guard_env() -> Env {
    let mut env = Env::bare(&[]);
    fs::write(
        env.adapter_state_dir("guard").join("config.toml"),
        "sample_interval_seconds = 1\n\
         [gate]\ntick_ms = 50\n\
         [slot_rules.build]\nmin_slots = 3\nmax_slots = 3\n\
         [retry.engine]\nmax_attempts = 3\nbackoff_seconds = 1\nbackoff_max_seconds = 1\njitter_percent = 0\n",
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

fn acquire(env: &Env, options: &[&str], code: i32) -> String {
    let mut args = vec!["acquire", "--project", "work", "--class", "build"];
    args.extend_from_slice(options);
    let result = gate(env, &args);
    assert_eq!(result.code, code, "{}", result.all());
    result
        .stdout
        .split_whitespace()
        .find_map(|field| field.strip_prefix("ticket="))
        .unwrap()
        .to_owned()
}

fn queue(env: &Env) -> Value {
    let result = gate(env, &["queue", "--json"]);
    assert_eq!(result.code, 0, "{}", result.all());
    serde_json::from_str::<Value>(&result.stdout).unwrap()["result"].clone()
}

fn records(env: &Env) -> Vec<Value> {
    fs::read_to_string(env.adapter_state_dir("guard").join("jobs.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn grants_only_one_ticket_per_mutex_even_in_one_tick() {
    let env = guard_env();
    let blocker = acquire(&env, &["--weight", "3"], 0);
    let one = acquire(&env, &["--mutex", "engine-v1"], 10);
    let two = acquire(&env, &["--mutex", "engine-v1"], 10);
    let three = acquire(&env, &["--mutex", "engine-v2"], 10);
    assert_eq!(gate(&env, &["release", &blocker]).code, 0);
    let current = queue(&env);
    assert_eq!(current["running"].as_array().unwrap().len(), 2);
    assert_eq!(current["running"][0]["ticket"], one);
    assert_eq!(current["running"][1]["ticket"], three);
    assert_eq!(current["queue"][0]["ticket"], two);
    assert_eq!(current["queue"][0]["reason"], "mutex_engine-v1_busy");
    assert_eq!(gate(&env, &["release", &one]).code, 0);
    assert_eq!(queue(&env)["running"][1]["ticket"], two);
}

#[test]
fn refuses_a_conflict_without_a_policy_and_keeps_the_lease() {
    let env = guard_env();
    let id = acquire(&env, &[], 0);
    let result = gate(&env, &["release", &id, "--exit", "7", "--conflict"]);
    assert_eq!(result.code, 2, "{}", result.all());
    assert!(result.all().contains("E_GUARD_GATE_RETRY"));
    assert_eq!(queue(&env)["running"][0]["ticket"], id);
}

#[test]
fn release_without_conflict_never_requeues() {
    let env = guard_env();
    let id = acquire(&env, &["--retry", "engine"], 0);
    assert_eq!(gate(&env, &["release", &id, "--exit", "7"]).code, 0);
    assert_eq!(queue(&env)["queue"], serde_json::json!([]));
    let jobs = records(&env);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["outcome"], "failed");
}

#[test]
fn resumes_backoff_after_restarting_guard() {
    let env = guard_env();
    let id = acquire(&env, &["--retry", "engine", "--mutex", "engine-v1"], 0);
    let release = gate(&env, &["release", &id, "--exit", "7", "--conflict"]);
    assert_eq!(release.code, 0, "{}", release.all());
    assert!(
        release.stdout.contains("reason=retry_backoff"),
        "{}",
        release.all()
    );
    let next = release
        .stdout
        .split_whitespace()
        .find_map(|word| word.strip_prefix("ticket="))
        .unwrap();
    let disable = env.cli(&["adapter", "disable", "guard"]);
    assert_eq!(disable.code, 0, "{}", disable.all());
    let info = env.adapter_info();
    let enabled = env.cli(&[
        "adapter",
        "enable",
        "guard",
        "--accept",
        info["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(enabled.code, 0, "{}", enabled.all());
    assert!(wait_for(5, || {
        queue(&env)["running"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["ticket"] == next)
    }));
    assert_eq!(gate(&env, &["release", next]).code, 0);
    let jobs = records(&env);
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0]["job_id"], id);
    assert_eq!(jobs[1]["job_id"], id);
    assert_eq!(jobs[1]["attempt"], 2);
}
