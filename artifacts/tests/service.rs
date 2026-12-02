#[path = "common/history.rs"]
mod history;

#[path = "common/service.rs"]
mod service;

use std::fs;
use std::os::unix::fs::symlink;

use serde_json::{json, Value};
use service::{agent_rpc, invoke, result, setup};

#[test]
fn the_manifest_stays_inside_its_limits() {
    let manifest: Value = serde_json::from_str(
        &fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["kind"], "tool");
    let verbs = manifest["provides"]["verbs"].as_array().unwrap();
    assert_eq!(verbs.len(), 1);
    let verb = &verbs[0];
    assert_eq!(verb["name"], "artifacts");
    assert_eq!(verb["tier"], "caution");
    assert_eq!(verb["mode"], "relayed");
    assert_eq!(verb["max_runtime_secs"], 300);
    assert!(verb["args_summary"].as_str().unwrap().len() <= 120);
    let permissions = &manifest["permissions"];
    assert_eq!(permissions["fs"]["read"], json!(["$CWD", "$STATE"]));
    assert_eq!(permissions["fs"]["write"], json!(["$STATE", "$CWD"]));
    assert_eq!(permissions["network"]["mode"], "none");
    assert_eq!(permissions["spawn"]["mode"], "none");
    assert_eq!(
        permissions["host"],
        json!({"level": "read", "scope": "opted-in"})
    );
    assert_eq!(
        permissions["requires_enforcement"],
        json!(["network", "fs_read", "fs_write", "spawn"])
    );
    assert_eq!(manifest["min_daemon"], "0.5.0-rc.4");
}

#[test]
fn relayed_verbs_protect_check_and_verify_under_the_real_daemon() {
    let Some(env) = setup() else { return };
    let project = env.project();
    fs::create_dir_all(project.join("evidence/run1")).unwrap();
    fs::create_dir(project.join("scratch")).unwrap();
    symlink(
        project.join("evidence/run1"),
        project.join("scratch/shortcut"),
    )
    .unwrap();

    let evidence = project.join("evidence");
    let evidence = evidence.to_str().unwrap();
    let preview = result(invoke(
        &env,
        &["--dry-run"],
        &["protect", "add", evidence, "--reason", "keep"],
    ));
    assert_eq!(preview["dry_run"], true);
    assert!(!env
        .adapter_state_dir("artifacts")
        .join("protected")
        .exists());
    let added = result(invoke(
        &env,
        &[],
        &["protect", "add", evidence, "--reason", "keep"],
    ));
    assert!(added["rule"]["id"].as_str().unwrap().starts_with("r-"));
    assert_eq!(added["record"]["entry"]["actor"], "human:cli");

    // the working directory is readable: a relative path and a link resolve
    let inside = invoke(&env, &[], &["protect", "check", "evidence/run1/new-file"]);
    assert_eq!(inside.code, 3, "{}", inside.all());
    let text = env.cli_raw(&["artifacts", "protect", "check", "evidence/run1/new-file"]);
    assert_eq!(text.code, 3, "{}", text.all());
    assert!(text.stdout.contains("protected r-"), "{}", text.all());
    let linked = invoke(&env, &[], &["protect", "check", "scratch/shortcut"]);
    assert_eq!(linked.code, 3, "{}", linked.all());
    let free = invoke(&env, &[], &["protect", "check", "scratch"]);
    assert_eq!(free.code, 0, "{}", free.all());
    let escape = invoke(&env, &[], &["protect", "check", "scratch/../evidence/run1"]);
    assert_eq!(escape.code, 3, "{}", escape.all());

    let listed = result(invoke(&env, &[], &["protect", "list"]));
    assert_eq!(listed["rules"].as_array().unwrap().len(), 1);
    let exported = env.cli_raw(&["artifacts", "protect", "export"]);
    assert_eq!(exported.code, 0, "{}", exported.all());
    assert!(exported.stdout.contains("[[rule]]"), "{}", exported.stdout);
    assert_eq!(
        result(invoke(&env, &[], &["protect", "verify"]))["records"],
        1
    );

    let usage = invoke(&env, &[], &["protect", "add"]);
    assert_eq!(usage.code, 2, "{}", usage.all());
    let list = env
        .adapter_state_dir("artifacts")
        .join("protected/protected.toml");
    let bytes = fs::read_to_string(&list).unwrap();
    fs::write(&list, bytes.replace("keep", "kept")).unwrap();
    let verify = invoke(&env, &[], &["protect", "verify"]);
    assert_eq!(verify.code, 1, "{}", verify.all());
    assert!(
        verify.all().contains("does not match the history"),
        "{}",
        verify.all()
    );
}

#[test]
fn the_agent_socket_cannot_add_a_rule() {
    let Some(env) = setup() else { return };
    let refused = agent_rpc(
        &env,
        json!({
            "type": "adapter", "op": "invoke", "verb": "artifacts",
            "cwd": env.project(),
            "argv": ["protect", "add", "/data/evidence", "--reason", "agent"],
        }),
    );
    assert_eq!(refused["code"], "E_POLICY_DENIED", "{refused}");
    let listed = result(invoke(&env, &[], &["protect", "list"]));
    assert_eq!(listed["rules"].as_array().unwrap().len(), 0);
}

#[test]
fn a_relayed_add_hashes_a_file_under_the_working_directory_grant() {
    let Some(env) = setup() else { return };
    fs::write(env.project().join("build.log"), b"abc").unwrap();
    let bound = result(invoke(&env, &[], &["root", "add", "project"]));
    assert_eq!(bound["root"]["path"], env.project().to_str().unwrap());
    let added = result(invoke(
        &env,
        &[],
        &[
            "add",
            "--root",
            "project",
            "build.log",
            "--proof",
            "owner-seen",
        ],
    ));
    assert_eq!(added["changes"][0]["path"], "build.log");
    assert_eq!(
        added["changes"][0]["sha256"],
        oxidepm_adapter_ledger::journal::hash(b"abc")
    );
}

#[test]
fn the_agent_socket_cannot_set_a_human_proof_class() {
    let Some(env) = setup() else { return };
    result(invoke(&env, &[], &["root", "add", "project"]));
    fs::write(env.project().join("build.log"), b"abc").unwrap();
    for proof in ["player-seen", "owner-seen"] {
        let refused = agent_rpc(
            &env,
            json!({
                "type": "adapter", "op": "invoke", "verb": "artifacts",
                "cwd": env.project(),
                "argv": ["add", "--root", "project", "--proof", proof, "build.log"],
            }),
        );
        assert_eq!(refused["code"], "E_POLICY_DENIED", "{refused}");
    }
    assert_eq!(
        result(invoke(&env, &[], &["head", "--root", "project"]))["records"],
        0
    );
}

#[test]
fn manifest_json_and_cwd_grant_stay_consistent_under_the_daemon() {
    let Some(env) = setup() else { return };
    let project = env.project();
    let nested = project.join("out");
    fs::create_dir(&nested).unwrap();
    fs::write(project.join("sibling.log"), b"abc").unwrap();
    fs::write(nested.join("build.log"), b"abc").unwrap();
    result(invoke(&env, &[], &["root", "add", "project"]));
    result(invoke(
        &env,
        &[],
        &["add", "--root", "project", "sibling.log"],
    ));
    let subdir_add = result(invoke_in(
        &env,
        &nested,
        &[
            "add",
            "--root",
            "project",
            "build.log",
            "--kind",
            "log",
            "--lane",
            "build",
        ],
    ));
    assert_eq!(subdir_add["changes"][0]["path"], "out/build.log");

    let mut list = result(invoke(
        &env,
        &[],
        &["list", "--root", "project", "--lane", "build"],
    ));
    assert!(list["rows"][0]["created"].as_u64().unwrap() > 0);
    list["rows"][0]["created"] = json!(0);
    let verify = invoke_in(&env, &nested, &["verify", "--root", "project"]);
    assert_eq!(verify.code, 4, "{}", verify.all());
    let verify: Value = serde_json::from_str(&verify.stdout).unwrap();
    let golden: Value = serde_json::from_str(include_str!("golden/manifest-result.json")).unwrap();
    assert_eq!(json!({"list": list, "verify": verify["result"]}), golden);
}

fn invoke_in(
    env: &oxidepm_runtime_testkit::Env,
    cwd: &std::path::Path,
    argv: &[&str],
) -> oxidepm_runtime_testkit::Run {
    use std::process::{Command, Stdio};

    let result = Command::new(&oxidepm_runtime_testkit::core_bins().cli)
        .args(["--json", "artifacts"])
        .args(argv)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    oxidepm_runtime_testkit::Run {
        code: result.status.code().unwrap_or(-1),
        stdout: String::from_utf8(result.stdout).unwrap(),
        stderr: String::from_utf8(result.stderr).unwrap(),
    }
}

#[test]
fn the_daemon_shows_the_working_directory_write_grant() {
    let Some(env) = setup() else { return };
    let info = env.cli_raw(&["adapter", "info", "artifacts"]);
    assert_eq!(info.code, 0, "{}", info.all());
    assert!(
        info.stdout.contains("writes $STATE, $CWD") || info.stdout.contains("writes $CWD, $STATE"),
        "{}",
        info.all()
    );
}

#[test]
fn prune_apply_refuses_a_different_working_directory() {
    let Some(env) = setup() else { return };
    let project = env.project();
    let another = env.dir.path().join("another");
    fs::create_dir(&another).unwrap();
    fs::write(project.join("file"), b"original").unwrap();
    fs::write(another.join("file"), b"other bytes").unwrap();
    result(invoke(&env, &[], &["root", "add", "project"]));
    result(invoke(&env, &[], &["add", "--root", "project", "file"]));
    result(invoke(
        &env,
        &[],
        &[
            "retention",
            "set",
            "default",
            "--min-age-days",
            "1",
            "--root",
            "project",
        ],
    ));
    let state = env.adapter_state_dir("artifacts").join("manifests/project");
    history::age_manifest(&state);
    let plan = result(invoke(&env, &[], &["prune", "plan", "--root", "project"]));
    let id = plan["plan_id"].as_str().unwrap();
    let approval = result(invoke(
        &env,
        &[],
        &["prune", "request", id, "--root", "project"],
    ));
    let approval_id = approval["approval"]["id"].as_str().unwrap();
    service::approve(&env, approval_id);
    for cwd in [&another, &project.join("nested")] {
        fs::create_dir_all(cwd).unwrap();
        let refused = invoke_in(
            &env,
            cwd,
            &["prune", "apply", id, approval_id, "--root", "project"],
        );
        assert_ne!(refused.code, 0, "{}", refused.all());
        assert!(
            refused.all().contains("run this from the root directory"),
            "{}",
            refused.all()
        );
        assert!(!cwd.join(".oxidepm-quarantine").exists());
    }
    assert_eq!(fs::read(project.join("file")).unwrap(), b"original");
    assert_eq!(fs::read(another.join("file")).unwrap(), b"other bytes");
    assert_eq!(
        result(invoke(
            &env,
            &[],
            &["prune", "apply", id, approval_id, "--root", "project"]
        ))["moved"],
        1,
    );
}

#[test]
fn the_agent_socket_cannot_request_apply_or_restore_a_prune_plan() {
    let Some(env) = setup() else { return };
    for argv in [
        json!(["prune", "request", "p-000000000000", "--root", "project"]),
        json!([
            "prune",
            "apply",
            "p-000000000000",
            "apr_00000000000000000000000000000000",
            "--root",
            "project"
        ]),
        json!(["restore", "p-000000000000", "--root", "project"]),
    ] {
        let refused = agent_rpc(
            &env,
            json!({
                "type": "adapter", "op": "invoke", "verb": "artifacts", "cwd": env.project(), "argv": argv,
            }),
        );
        assert_eq!(refused["code"], "E_POLICY_DENIED", "{refused}");
    }
}

#[test]
fn the_launcher_limits_artifact_writes_to_the_working_directory_and_state() {
    use std::process::Command;

    let Some(env) = setup() else { return };
    let manifest: Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    let permissions = &manifest["permissions"];
    let project = env.project();
    let state = env.adapter_state_dir("artifacts");
    let expand = |access: &str| {
        permissions["fs"][access]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| match path.as_str().unwrap() {
                "$CWD" => &project,
                "$STATE" => &state,
                path => panic!("unexpected artifact grant path {path}"),
            })
            .collect::<Vec<_>>()
    };
    let profile = json!({
        "memory_mb": permissions["memory_mb"], "nofile": 256,
        "fsize_bytes": 64 * 1024 * 1024, "nice": 10, "oom_score_adj": 1000,
        "network": permissions["network"]["mode"], "listen_ports": [],
        "read_any": false, "read": expand("read"), "write": expand("write"),
        "spawn": permissions["spawn"]["mode"], "programs": [],
        "state_dir": state, "daemon_home": env.home,
        "require": permissions["requires_enforcement"],
    });
    let sibling = env.dir.path().join("sibling");
    fs::create_dir(&sibling).unwrap();
    let launcher = oxidepm_runtime_testkit::core_bins()
        .daemon
        .with_file_name("oxidepm-sandbox");
    for (file, expected) in [
        (project.join("write-probe"), "allowed"),
        (sibling.join("write-probe"), "refused"),
    ] {
        let report = Command::new(&launcher)
            .args(["selftest", "--profile", &profile.to_string(), "--plan"])
            .arg(json!({"write_outside": file}).to_string())
            .output()
            .unwrap();
        assert!(
            report.status.success(),
            "{}",
            String::from_utf8_lossy(&report.stderr)
        );
        let report: Value = serde_json::from_slice(&report.stdout).unwrap();
        assert_eq!(
            report["attempts"]["write_outside"]["result"], expected,
            "{report}"
        );
        assert_eq!(file.exists(), expected == "allowed");
    }
}

#[test]
fn judge_relays_verdicts_from_the_working_directory() {
    let Some(env) = setup() else { return };
    let project = env.project();
    let cwd = project.join("run");
    fs::create_dir(&cwd).unwrap();
    fs::create_dir(cwd.join("out")).unwrap();
    let fixture = include_bytes!("fixtures/judge/run-result.json");
    let rules = std::str::from_utf8(include_bytes!("fixtures/judge/judge.toml"))
        .unwrap()
        .replace("[]", "[\"run/out/evidence.txt\"]");
    fs::write(cwd.join("run-result.json"), fixture).unwrap();
    fs::write(cwd.join("judge.toml"), rules).unwrap();
    fs::write(cwd.join("out/evidence.txt"), "evidence").unwrap();
    result(invoke(&env, &[], &["root", "add", "project"]));
    result(invoke(
        &env,
        &[],
        &["add", "--root", "project", "run/out/evidence.txt"],
    ));
    let args = [
        "judge",
        "run-result.json",
        "--rules",
        "judge.toml",
        "--root",
        "project",
    ];
    let check = |args: &[&str], code, verdict| {
        let reply = invoke_in(&env, &cwd, args);
        assert_eq!(reply.code, code, "{}", reply.all());
        let value: Value = serde_json::from_str(&reply.stdout).unwrap();
        let data = value["result"].clone();
        assert_eq!(data["verdict"], verdict, "{value}");
        data
    };
    let missing = check(&args, 5, "inconclusive");
    assert_eq!(missing["reasons"][0]["code"], "missing_results_file");
    assert_eq!(missing["evidence_ids"], json!([1]));
    fs::write(cwd.join("out/results.xml"), "<testsuite/>").unwrap();
    let pass = check(&args, 0, "pass");
    assert_eq!(pass["evidence_ids"], json!([2]));
    assert_eq!(pass["proof_class"], "integration");
    assert_eq!(pass["judgement_sha256"].as_str().unwrap().len(), 64);
    let dry = check(&[&args[..], &["--dry-run"]].concat(), 0, "pass");
    assert_eq!(dry["evidence_ids"], json!([]));
    assert!(dry["judgement_sha256"].is_null());
    fs::create_dir(project.join("out")).unwrap();
    fs::write(project.join("out/results.xml"), "<testsuite/>").unwrap();
    let global = result(invoke(
        &env,
        &["--dry-run"],
        &[
            "judge",
            "run/run-result.json",
            "--rules",
            "run/judge.toml",
            "--root",
            "project",
        ],
    ));
    assert_eq!(global["evidence_ids"], json!([]));

    let mut failure: Value = serde_json::from_slice(fixture).unwrap();
    failure["tests"]["passed"] = json!(117);
    failure["tests"]["failed"] = json!(3);
    fs::write(cwd.join("run-result.json"), failure.to_string()).unwrap();
    let fail = check(&args, 1, "fail");
    assert_eq!(fail["reasons"][0]["code"], "too_many_failures");
    assert_eq!(fail["evidence_ids"], json!([3]));
    let usage = invoke_in(&env, &cwd, &["judge", "run-result.json"]);
    assert_eq!(usage.code, 2, "{}", usage.all());
    assert_eq!(
        result(invoke(&env, &[], &["judge", "verify"]))["records"],
        3
    );
}

#[test]
fn judge_cannot_be_invoked_by_the_agent_socket() {
    let Some(env) = setup() else { return };
    let denied = agent_rpc(
        &env,
        json!({
            "type": "adapter", "op": "invoke", "verb": "artifacts", "cwd": env.project(),
            "argv": ["judge", "run-result.json", "--rules", "judge.toml"],
        }),
    );
    assert_eq!(denied["code"], "E_POLICY_DENIED", "{denied}");
    assert!(!env.adapter_state_dir("artifacts").join("judge").exists());
}
