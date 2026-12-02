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

#[test]
fn line_judging_records_private_evidence_and_keeps_exit_only_mode() {
    use std::os::unix::fs::PermissionsExt;

    let Some(env) = setup() else { return };
    let state = env.adapter_state_dir("runs");
    let program = ["/bin/sh", "-c", "printf 'BUILD OK\\n'"];
    let args = [
        "build",
        "--source",
        "abcd",
        "--tree",
        "ef01",
        "--pass-line",
        "^BUILD OK$",
        "--",
        program[0],
        program[1],
        program[2],
    ];
    let run = runs(&env, &[], "runs-exec", &args);
    assert_eq!(run.code, 0, "{}", run.all());
    let record = result(&run);
    assert_eq!(record["state"], "passed");
    let path = record["detail"]["summary"].as_str().unwrap();
    assert_eq!(
        path,
        format!("runs/summaries/{}.json", record["run_id"].as_str().unwrap())
    );
    let path_on_disk = state.join(path);
    assert_eq!(
        fs::metadata(&path_on_disk).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let bytes = fs::read(&path_on_disk).unwrap();
    let sha = oxidepm_runtime_testkit::hex(&bytes);
    assert_eq!(record["detail"]["summary_sha256"], sha);
    let summary: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(summary["schema"], "runs-summary");
    assert_eq!(summary["run_id"], record["run_id"]);
    assert_eq!(summary["source_id"], "abcd");
    assert_eq!(summary["tree_hash"], "ef01");
    assert_eq!(summary["verdict"], "PASS");
    let row = &summary["rows"][0];
    assert_eq!(row["verdict"], "PASS");
    assert_eq!(row["code"], Value::Null);
    assert_eq!(row["log"], record["detail"]["log"]);
    assert_eq!(
        row["log_sha256"],
        oxidepm_runtime_testkit::hex(&fs::read(state.join(row["log"].as_str().unwrap())).unwrap())
    );

    let mut plain_args = vec!["runs-exec"];
    plain_args.extend_from_slice(&args);
    let plain = env.cli_raw(&plain_args);
    assert_eq!(plain.code, 0, "{}", plain.all());
    let evidence: Value = plain
        .stdout
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .expect("the reply prints a JSON evidence link");
    assert_eq!(evidence["kind"], "gate");
    let evidence_bytes = fs::read(state.join(evidence["ref"].as_str().unwrap())).unwrap();
    assert_eq!(
        evidence["checksum"],
        oxidepm_runtime_testkit::hex(&evidence_bytes)
    );

    let weak = runs(
        &env,
        &[],
        "runs-exec",
        &["build", "--", program[0], program[1], program[2]],
    );
    assert_eq!(weak.code, 0, "{}", weak.all());
    assert_eq!(result(&weak)["state"], "passed");
    assert!(result(&weak)["detail"].get("summary").is_none());
}

#[test]
fn line_judging_fails_for_missing_forbidden_and_capped_output() {
    let Some(env) = setup() else { return };
    for (flags, program, state, code) in [
        (
            &["--pass-line", "^BUILD OK$"][..],
            "echo starting",
            "failed",
            "pass_line_missing",
        ),
        (
            &["--forbid", "^ERROR"][..],
            "echo starting",
            "failed",
            "no_pass_line_declared",
        ),
        (
            &[
                "--pass-line",
                "^BUILD OK$",
                "--forbid",
                "ERROR",
                "--forbid",
                "WARNING",
            ][..],
            "printf 'BUILD OK\\n\\033[31mWARNING\\033[0m\\n'",
            "failed",
            "forbidden_line",
        ),
        (
            &["--pass-line", "^BUILD OK$", "--wall", "1"][..],
            "echo 'BUILD OK'; sleep 30",
            "capped",
            "capped",
        ),
    ] {
        let mut args = vec!["build"];
        args.extend_from_slice(flags);
        args.extend(["--", "/bin/sh", "-c", program]);
        let run = runs(&env, &[], "runs-exec", &args);
        assert_eq!(run.code, 1, "{}", run.all());
        let record = result(&run);
        assert_eq!(record["state"], state);
        let path = record["detail"]["summary"].as_str().unwrap();
        let bytes = fs::read(env.adapter_state_dir("runs").join(path)).unwrap();
        let summary: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(summary["verdict"], "FAIL");
        assert_eq!(summary["rows"][0]["code"], code);
        assert!(!summary["rows"][0]["text"]
            .as_str()
            .unwrap()
            .chars()
            .any(char::is_control));
        assert!(!summary["rows"][0]["text"]
            .as_str()
            .unwrap()
            .contains("[31m"));
    }
}

#[test]
fn invalid_line_rules_are_usage_errors_and_do_not_start_a_run() {
    let Some(env) = setup() else { return };
    for (flag, pattern) in [
        ("--pass-line", "["),
        ("--pass-line", &"x".repeat(257)),
        ("--forbid", r"(?:\p{L}{100}){100}"),
    ] {
        let run = runs(
            &env,
            &[],
            "runs-exec",
            &["build", flag, pattern, "--", "/bin/sh", "-c", "touch made"],
        );
        assert_eq!(run.code, 2, "{}", run.all());
        assert!(
            result(&run)["error"].as_str().unwrap().contains("pattern"),
            "{}",
            run.all()
        );
    }
    assert!(!env.project().join("made").exists());
    assert!(!env
        .adapter_state_dir("runs")
        .join("runs/records.jsonl")
        .exists());
}

#[test]
fn exports_an_artifacts_result_and_its_summary_from_line_judging() {
    use std::os::unix::fs::PermissionsExt;

    let Some(env) = setup() else { return };
    let schema: Value = serde_json::from_str(include_str!(
        "../../artifacts/schemas/run-result.schema.json"
    ))
    .unwrap();
    fs::create_dir(env.project().join("out")).unwrap();
    for (file, proof, command, verdict, expected_exit) in [
        ("out/passed.json", None, "echo OK", "PASS", 0),
        (
            "out/failed.json",
            Some("integration"),
            "echo missing",
            "FAIL",
            1,
        ),
    ] {
        let path = env.project().join(file);
        let arg = if proof.is_some() {
            path.to_str().unwrap()
        } else {
            file
        };
        let mut args = vec!["build", "--pass-line", "^OK$", "--result-json", arg];
        if let Some(proof) = proof {
            args.extend(["--proof-class", proof]);
        }
        args.extend(["--", "/bin/sh", "-c", command]);
        let run = runs(&env, &[], "runs-exec", &args);
        assert_eq!(run.code, expected_exit, "{}", run.all());
        let record = result(&run);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let exported: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        for (value, spec) in [
            (&exported, &schema),
            (&exported["tests"], &schema["properties"]["tests"]),
        ] {
            for key in spec["required"].as_array().unwrap() {
                assert!(value.get(key.as_str().unwrap()).is_some(), "{key}");
            }
            for key in value.as_object().unwrap().keys() {
                assert!(spec["properties"].get(key).is_some(), "{key}");
            }
        }
        assert_eq!(exported["schema"], schema["properties"]["schema"]["const"]);
        assert!(schema["properties"]["proof_class"]["enum"]
            .as_array()
            .unwrap()
            .contains(&exported["proof_class"]));
        assert_eq!(exported["proof_class"], proof.unwrap_or("bot-proven"));
        assert_eq!(exported["suite"], "build");
        assert!(exported["started"].as_u64().unwrap() > 0);
        assert!(exported["finished"].as_u64().unwrap() >= exported["started"].as_u64().unwrap());
        assert_eq!(exported["exit_code"], 0);
        assert_eq!(
            exported["tests"],
            serde_json::json!({
                "total": 1, "passed": 1 - expected_exit, "failed": expected_exit, "errors": 0, "skipped": 0
            })
        );
        assert!(exported.get("survivors").is_none());
        let copy = fs::read(
            env.project()
                .join(exported["results_file"].as_str().unwrap()),
        )
        .unwrap();
        let summary: Value = serde_json::from_slice(&copy).unwrap();
        assert_eq!(summary["verdict"], verdict);
        assert_eq!(exported["notes"], summary["rows"][0]["text"]);
        assert_eq!(
            record["detail"]["summary_sha256"],
            oxidepm_runtime_testkit::hex(&copy)
        );
    }
}

#[test]
fn result_export_does_not_overwrite_an_existing_file() {
    let Some(env) = setup() else { return };
    let path = env.project().join("result.json");
    fs::write(&path, "keep").unwrap();
    let run = runs(
        &env,
        &[],
        "runs-exec",
        &[
            "build",
            "--pass-line",
            "^OK$",
            "--result-json",
            "result.json",
            "--",
            "/bin/sh",
            "-c",
            "echo OK",
        ],
    );
    assert_eq!(run.code, 1, "{}", run.all());
    let record = result(&run);
    assert_eq!(record["state"], "failed");
    assert!(record["detail"]["evidence_error"]
        .as_str()
        .unwrap()
        .contains("exists"));
    assert!(record["detail"]["summary"].is_string());
    assert_eq!(fs::read_to_string(path).unwrap(), "keep");
    assert!(!env
        .project()
        .join(format!(
            "{}.summary.json",
            record["run_id"].as_str().unwrap()
        ))
        .exists());
}
