use std::fs;
use std::time::{Duration, Instant};

use oxidepm_runtime_testkit::{wait_for, Adapter, Env, Run};
use serde_json::Value;

fn setup() -> Option<Env> {
    setup_with_fingerprint().map(|(env, _)| env)
}

fn setup_with_fingerprint() -> Option<(Env, String)> {
    let env = Env::bare(&[]);
    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-runs"),
    );
    let package = adapter.package();
    let archive = env.dir.path().join("runs.tar.gz");
    fs::write(&archive, package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());

    let status = env.rpc(serde_json::json!({"type": "daemon_status"}));
    let enforced = status["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap();
    let enable = env.cli_raw(&[
        "adapter",
        "enable",
        "runs",
        "--accept",
        &package.fingerprint,
    ]);
    if !enforced {
        assert_ne!(enable.code, 0, "{}", enable.all());
        return None;
    }
    assert_eq!(enable.code, 0, "{}\n{}", enable.all(), env.daemon_stderr());
    Some((env, package.fingerprint))
}

fn runs(env: &Env, options: &[&str], verb: &str, argv: &[&str]) -> Run {
    let mut args = vec!["--json"];
    args.extend_from_slice(options);
    args.push(verb);
    args.extend_from_slice(argv);
    env.cli_raw(&args)
}

fn result(run: &Run) -> Value {
    serde_json::from_str::<Value>(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()))["result"]
        .clone()
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only probes.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn a_no_op_run_is_recorded_and_the_record_outlives_the_adapter() {
    let Some((env, fingerprint)) = setup_with_fingerprint() else {
        return;
    };
    let run = runs(
        &env,
        &[],
        "runs",
        &["noop", "nightly", "--source", "abc123"],
    );
    assert_eq!(run.code, 0, "{}", run.all());
    let record = result(&run);
    assert_eq!(record["state"], "passed");
    assert_eq!(record["campaign"], "nightly");
    assert_eq!(record["source_id"], "abc123");

    let list = result(&runs(&env, &[], "runs", &["list"]));
    assert_eq!(list["runs"].as_array().unwrap().len(), 1);
    assert_eq!(list["runs"][0]["run_id"], record["run_id"]);

    let off = env.cli_raw(&["adapter", "disable", "runs"]);
    assert_eq!(off.code, 0, "{}", off.all());
    let on = env.cli_raw(&["adapter", "enable", "runs", "--accept", &fingerprint]);
    assert_eq!(on.code, 0, "{}", on.all());
    let list = result(&runs(&env, &[], "runs", &["list"]));
    assert_eq!(list["runs"].as_array().unwrap().len(), 1);
    let verify = result(&runs(&env, &[], "runs", &["verify"]));
    assert!(verify["records"].as_u64().unwrap() >= 2);
    let text =
        fs::read_to_string(env.adapter_state_dir("runs").join("runs/records.jsonl")).unwrap();
    assert!(text.lines().count() >= 2);
}

#[test]
fn a_dry_run_starts_and_records_nothing() {
    let Some(env) = setup() else { return };
    let run = runs(
        &env,
        &["--dry-run"],
        "runs-exec",
        &["soak", "--", "/bin/sh", "-c", "touch made"],
    );
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(result(&run)["dry_run"], true);
    assert!(!env.project().join("made").exists());
    assert!(!env
        .adapter_state_dir("runs")
        .join("runs/records.jsonl")
        .exists());
}

#[test]
fn the_wall_cap_ends_the_process_group_and_records_capped() {
    let Some(env) = setup() else { return };
    let pidfile = env.project().join("child.pid");
    let script = "sleep 60 & echo $! > child.pid; wait";
    let started = Instant::now();
    let run = runs(
        &env,
        &[],
        "runs-exec",
        &["soak", "--wall", "1", "--", "/bin/sh", "-c", script],
    );
    assert_eq!(run.code, 1, "{}\n{}", run.all(), env.daemon_stderr());
    assert!(started.elapsed() < Duration::from_secs(20));
    let record = result(&run);
    assert_eq!(record["state"], "capped");
    assert_eq!(record["detail"]["reason"], "wall cap reached");
    let pid: i32 = fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_for(5, || !alive(pid)),
        "the child of the program is still running"
    );
    let history = result(&runs(
        &env,
        &[],
        "runs",
        &["show", record["run_id"].as_str().unwrap()],
    ));
    let states: Vec<&str> = history["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["preflight", "running", "rolling_back", "capped"]);
}

#[test]
fn an_exit_code_decides_passed_or_failed() {
    let Some(env) = setup() else { return };
    let ok = runs(
        &env,
        &[],
        "runs-exec",
        &["build", "--", "/bin/sh", "-c", "echo hi"],
    );
    assert_eq!(ok.code, 0, "{}", ok.all());
    assert_eq!(result(&ok)["state"], "passed");
    let bad = runs(
        &env,
        &[],
        "runs-exec",
        &["build", "--", "/bin/sh", "-c", "exit 7"],
    );
    assert_eq!(bad.code, 1);
    let record = result(&bad);
    assert_eq!(record["state"], "failed");
    assert_eq!(record["detail"]["exit_code"], 7);
}

#[test]
fn a_second_run_of_an_active_campaign_is_refused() {
    let Some(env) = setup() else { return };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            runs(
                &env,
                &[],
                "runs-exec",
                &["soak", "--wall", "4", "--", "/bin/sh", "-c", "sleep 30"],
            )
        });
        let lock = env.adapter_state_dir("runs").join("runs/locks/soak");
        assert!(
            wait_for(10, || lock.exists()),
            "the first run did not start"
        );
        std::thread::sleep(Duration::from_millis(500));
        let second = runs(
            &env,
            &[],
            "runs-exec",
            &["soak", "--", "/bin/sh", "-c", "true"],
        );
        assert_eq!(second.code, 1, "{}", second.all());
        assert_eq!(result(&second)["state"], "refused");
        assert!(result(&second)["detail"]["reason"]
            .as_str()
            .unwrap()
            .contains("active"));
        // another campaign is not held up
        let other = runs(
            &env,
            &[],
            "runs-exec",
            &["other", "--", "/bin/sh", "-c", "true"],
        );
        assert_eq!(other.code, 0, "{}", other.all());
        assert_eq!(result(&first.join().unwrap())["state"], "capped");
    });
    let again = runs(
        &env,
        &[],
        "runs-exec",
        &["soak", "--", "/bin/sh", "-c", "true"],
    );
    assert_eq!(again.code, 0, "{}", again.all());
}

#[test]
fn the_money_cap_stops_a_run_it_would_overspend() {
    let Some(env) = setup() else { return };
    let run = runs(
        &env,
        &[],
        "runs-exec",
        &[
            "soak",
            "--money-cap",
            "2",
            "--unit-cost",
            "1",
            "--unit-secs",
            "1",
            "--",
            "/bin/sh",
            "-c",
            "sleep 30",
        ],
    );
    assert_eq!(run.code, 1, "{}", run.all());
    let record = result(&run);
    assert_eq!(record["state"], "capped");
    assert_eq!(record["detail"]["reason"], "money cap reached");
    assert_eq!(record["detail"]["spent"], 2);
}

#[test]
fn bad_arguments_are_refused_without_a_record() {
    let Some(env) = setup() else { return };
    for argv in [
        vec!["Bad Name", "--", "true"],
        vec!["soak"],
        vec!["soak", "--wall", "0", "--", "true"],
        vec!["soak", "--money-cap", "5", "--", "true"],
    ] {
        let run = runs(&env, &[], "runs-exec", &argv);
        assert_eq!(run.code, 2, "{argv:?}: {}", run.all());
    }
    assert!(!env
        .adapter_state_dir("runs")
        .join("runs/records.jsonl")
        .exists());
}
