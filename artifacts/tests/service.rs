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
    assert_eq!(permissions["fs"]["write"], json!(["$STATE"]));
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
