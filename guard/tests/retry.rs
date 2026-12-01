use std::fs;
use std::process::{Command, Output};

use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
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

fn wrapper(env: &Env, preset: &str, options: &[&str], script: &str) -> Output {
    Command::new("bash")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tools/guard-run"))
        .current_dir(env.project())
        .env_remove("OXIDEPM_ACTOR")
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(core_bins().cli.parent().unwrap().to_owned())
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap(),
        )
        .args(["--project", "work", "--class", "build", "--no-fail-open"])
        .args(["--retry", "engine", "--retry-preset", preset])
        .args(options)
        .args(["--", "bash", "-c", script])
        .output()
        .unwrap()
}

const UNREAL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/presets/unreal-conflict.retry");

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

#[test]
fn succeeds_after_two_conflicts_as_one_job() {
    let env = guard_env();
    let output = wrapper(
        &env,
        UNREAL,
        &["--mutex", "engine-v1"],
        r#"
        attempt=1
        if [[ -f attempt ]]; then read -r attempt < attempt; fi
        printf '%s\n' "$((attempt + 1))" > attempt
        if ((attempt < 3)); then
            echo 'A conflicting instance of UnrealBuildTool is already running.' >&2
            exit 7
        fi
        echo built
        "#,
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"built\n");
    let jobs = records(&env);
    assert_eq!(jobs.len(), 3, "{jobs:?}");
    assert_eq!(jobs[0]["job_id"], jobs[0]["id"]);
    for (index, job) in jobs.iter().enumerate() {
        assert_eq!(job["job_id"], jobs[0]["job_id"]);
        assert_eq!(job["attempt"], index + 1);
    }
    assert_eq!(jobs[0]["outcome"], "retry_backoff");
    assert_eq!(jobs[1]["outcome"], "retry_backoff");
    assert_eq!(jobs[2]["exit_code"], 0);
    assert_eq!(jobs[2]["outcome"], "done");
}

#[test]
fn preserves_a_failure_outside_the_log_tail() {
    let env = guard_env();
    let log = env.project().join("build.log");
    let output = wrapper(
        &env,
        UNREAL,
        &["--log", log.to_str().unwrap()],
        r#"
        {
            echo 'A conflicting instance of UnrealBuildTool is already running.'
            printf '%65536s\n' ''
            echo 'Build failed'
        } > build.log
        exit 47
        "#,
    );
    assert_eq!(output.status.code(), Some(47), "{output:?}");
    let jobs = records(&env);
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0]["outcome"], "failed");
    assert_eq!(jobs[0]["exit_code"], 47);
    assert_eq!(jobs[0]["log_path"], log.to_str().unwrap());
}

#[test]
fn retry_cap_records_every_attempt_log() {
    let env = guard_env();
    let output = wrapper(
        &env,
        UNREAL,
        &[],
        "echo 'Result: ConflictingInstance'; exit 9",
    );
    assert_eq!(output.status.code(), Some(9), "{output:?}");
    let jobs = records(&env);
    assert_eq!(jobs.len(), 3, "{jobs:?}");
    assert_eq!(jobs[2]["outcome"], "retry_cap");
    assert_eq!(jobs[2]["exit_code"], 9);
    let paths = jobs[2]["attempt_log_paths"].as_array().unwrap();
    assert_eq!(paths.len(), 3);
    for (job, path) in jobs.iter().zip(paths) {
        assert_eq!(&job["log_path"], path);
        assert_eq!(
            fs::read_to_string(path.as_str().unwrap()).unwrap(),
            "Result: ConflictingInstance\n"
        );
    }
    assert_ne!(paths[0], paths[1]);
    assert_ne!(paths[1], paths[2]);
    assert_eq!(queue(&env)["queue"], serde_json::json!([]));
}

#[test]
fn retries_a_listed_exit_and_matches_patterns_literally() {
    let env = guard_env();
    let preset = env.project().join("custom.retry");
    fs::write(&preset, "# local rules\nexit=47\npattern=mutex [held]*\n").unwrap();
    let output = wrapper(
        &env,
        preset.to_str().unwrap(),
        &[],
        r#"
        if [[ ! -f ran ]]; then touch ran; exit 47; fi
        if [[ ! -f reran ]]; then touch reran; echo 'mutex [held]*'; exit 48; fi
        echo 'mutex h'
        echo 'Mutex [held]*'
        exit 49
        "#,
    );
    assert_eq!(output.status.code(), Some(49), "{output:?}");
    let jobs = records(&env);
    assert_eq!(jobs.len(), 3, "{jobs:?}");
    assert_eq!(jobs[2]["outcome"], "failed");
}

#[test]
fn skips_an_earlier_marker_in_an_appended_log() {
    let env = guard_env();
    let path = env.project().join("build.log");
    let output = wrapper(
        &env,
        UNREAL,
        &["--log", path.to_str().unwrap()],
        r#"
        if [[ ! -f build.log ]]; then
            echo 'Result: ConflictingInstance' >> build.log
            exit 21
        fi
        echo 'build failed' >> build.log
        exit 22
        "#,
    );
    assert_eq!(output.status.code(), Some(22), "{output:?}");
    let jobs = records(&env);
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    assert_eq!(jobs[0]["outcome"], "retry_backoff");
    assert_eq!(jobs[1]["outcome"], "failed");
}
