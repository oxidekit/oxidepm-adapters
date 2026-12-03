use std::fs;
use std::os::unix::fs::symlink;

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::verbs::execute;
use oxidepm_runtime_testkit::{wait_for, Adapter, Env};
use serde_json::{json, Value};

fn daemon() -> Env {
    let mut env = Env::bare(&[]);
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-runs"),
    ));
    env
}

fn call(args: &[&str], cwd: &str, dry_run: bool) -> InvokeParams {
    InvokeParams {
        verb: "runs-soak".into(),
        cwd: cwd.into(),
        argv: args.iter().map(|value| (*value).into()).collect(),
        dry_run,
        actor: ActorView {
            class: "cli".into(),
            label: "fixture".into(),
        },
        tty: false,
    }
}

fn reply(env: &Env, args: &[&str]) -> Value {
    let run = env.cli_raw(args);
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

fn start_app(env: &Env) -> u32 {
    let started = env.rpc(json!({
        "type": "start",
        "spec": {
            "id": 0,
            "name": "fixture",
            "mode": "cmd",
            "command": "sleep",
            "args": ["60"],
            "cwd": env.project(),
            "created_at": "2000-01-01T00:00:00Z",
            "restart_policy": {
                "auto_restart": false,
                "max_restarts": 0,
                "restart_delay_ms": 1000,
                "crash_window_secs": 60
            },
            "adapters": {"runs": {}}
        }
    }));
    assert_ne!(started["type"], "error", "{started}");
    let pid = env.wait_running("fixture");
    assert!(wait_for(15, || {
        env.rpc(json!({"type": "status_snapshot"}))["apps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|app| {
                app["name"] == "fixture" && app["tree"]["memory_bytes"].as_u64().unwrap_or(0) > 0
            })
    }));
    pid
}

#[test]
fn dry_run_lists_sources_without_creating_state_and_validates_options() {
    let area = tempfile::tempdir().unwrap();
    let state = area.path().join("unused");
    let cwd = area.path().to_str().unwrap();
    let plan = execute(
        &state,
        &call(
            &[
                "watch",
                "nightly",
                "--app",
                "fixture",
                "--disk-dir",
                ".",
                "--slice",
                "3",
                "--",
                "sh",
                "-c",
                "touch unexpected",
            ],
            cwd,
            true,
        ),
    )
    .unwrap();
    assert_eq!(plan.data["app"], "fixture");
    assert_eq!(plan.data["slice_secs"], 3);
    assert_eq!(plan.data["samples"], json!(["rss", "disk", "probe"]));
    assert!(!state.exists());
    assert!(!area.path().join("unexpected").exists());

    for extra in [
        ["--slice", "3301"],
        ["--interval", "0"],
        ["--max-rss-mib", "NaN"],
        ["--pgid", "1"],
        ["--fds-per-hour", "2"],
    ] {
        let args = ["watch", "nightly", "--app", "fixture", extra[0], extra[1]];
        assert!(
            execute(&state, &call(&args, cwd, true)).is_err(),
            "{extra:?}"
        );
    }
}

#[test]
fn samples_an_opted_in_app_and_times_a_local_probe() {
    let env = daemon();
    start_app(&env);
    let cwd = env.project();
    fs::create_dir(cwd.join("results")).unwrap();
    fs::write(cwd.join("results/output"), "test bytes").unwrap();
    symlink("/etc", cwd.join("results/linked")).unwrap();
    let result = reply(
        &env,
        &[
            "--json",
            "runs-soak",
            "watch",
            "fixture-soak",
            "--app",
            "fixture",
            "--slice",
            "3",
            "--interval",
            "1",
            "--disk-dir",
            "results",
            "--",
            "sh",
            "-c",
            "printf '%s\n' \"$$\" > probe.pid",
        ],
    );
    assert_eq!(result["slice_ended"], "time", "{result}");
    assert!(result["samples_taken"].as_u64().unwrap() >= 2, "{result}");
    let last = &result["last_sample"];
    assert!(last["rss_bytes"].as_u64().unwrap() > 0);
    assert_eq!(last["fds"], Value::Null);
    assert_eq!(last["disk_bytes"], Value::Null);
    assert!(last["probe_ms"].is_u64());
    let stored = reply(
        &env,
        &[
            "--json",
            "runs-soak",
            "series",
            "fixture-soak",
            "--last",
            "10",
        ],
    );
    assert_eq!(stored["samples"][0]["disk_bytes"], 10);
    let pid = fs::read_to_string(cwd.join("probe.pid"))
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    assert!(pid > 1);
    // SAFETY: the PID was written by this test's probe.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    let timed_out = reply(
        &env,
        &[
            "--json",
            "runs-soak",
            "watch",
            "slow-probe",
            "--app",
            "fixture",
            "--slice",
            "2",
            "--probe-timeout",
            "1",
            "--",
            "sh",
            "-c",
            "printf '%s\n' \"$$\" > slow.pid; exec sleep 20",
        ],
    );
    assert_eq!(timed_out["last_sample"]["probe_ms"], Value::Null);
    let pid = fs::read_to_string(cwd.join("slow.pid"))
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    assert!(pid > 1);
    // SAFETY: the PID was written by this test's timed-out probe.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    env.stop_all();
}

#[test]
fn subsequent_watch_appends_to_the_same_series() {
    let env = daemon();
    start_app(&env);
    for _ in 0..2 {
        reply(
            &env,
            &[
                "--json",
                "runs-soak",
                "watch",
                "chained",
                "--app",
                "fixture",
                "--slice",
                "1",
            ],
        );
    }
    let result = reply(
        &env,
        &["--json", "runs-soak", "series", "chained", "--last", "2"],
    );
    let series = result["samples"].as_array().unwrap();
    assert_eq!(series.len(), 2, "{result}");
    assert_eq!(series[0]["seq"], 1);
    assert_eq!(series[1]["seq"], 2);
    let path = env
        .adapter_state_dir("runs")
        .join("soak/chained/series.jsonl");
    assert_eq!(fs::read_to_string(path).unwrap().lines().count(), 2);
    env.stop_all();
}

#[test]
fn persists_and_audits_a_threshold_alarm_and_reports_a_gone_app() {
    let env = daemon();
    start_app(&env);
    let result = reply(
        &env,
        &[
            "--json",
            "runs-soak",
            "watch",
            "threshold",
            "--app",
            "fixture",
            "--slice",
            "3",
            "--interval",
            "1",
            "--max-rss-mib",
            "0.00001",
        ],
    );
    assert_eq!(result["alarms"][0]["code"], "max.rss", "{result}");
    assert_eq!(result["alarms"].as_array().unwrap().len(), 1);
    let saved = reply(&env, &["--json", "runs-soak", "show", "threshold"]);
    assert_eq!(saved["alarms"], result["alarms"]);
    let filtered = reply(
        &env,
        &["--json", "runs-soak", "show", "threshold", "--after", "1"],
    );
    assert_eq!(filtered["alarms"], json!([]));

    let state = env.adapter_state_dir("runs");
    let audit = state.ancestors().nth(3).unwrap().join("audit/audit.jsonl");
    assert!(
        wait_for(10, || {
            fs::read_to_string(&audit).is_ok_and(|contents| {
                contents.lines().any(|line| {
                    let Ok(record) = serde_json::from_str::<Value>(line) else {
                        return false;
                    };
                    record["adapter"]["name"] == "runs" && record["adapter"]["event"] == "note"
                })
            })
        }),
        "missing audit note in {}",
        audit.display()
    );

    env.stop_all();
    assert!(env.wait_state("fixture", "stopped"));
    let gone = reply(
        &env,
        &[
            "--json",
            "runs-soak",
            "watch",
            "threshold",
            "--app",
            "fixture",
            "--slice",
            "3",
        ],
    );
    assert_eq!(gone["slice_ended"], "gone");
    assert_eq!(gone["samples_taken"], 1);
    assert_eq!(gone["last_sample"]["gone"], true);
    assert_eq!(gone["alarms"][0]["code"], "process.gone");
}
