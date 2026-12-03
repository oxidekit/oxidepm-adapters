use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use oxidepm_adapter_kit::manifest_check::{assert_guarded_manifest, Allowances};
use oxidepm_adapter_kit::scrub::digest_hex;
use oxidepm_adapter_proto::permissions::Enforce;
use oxidepm_core::{approval::valid_id, paths::Paths};
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Package, Run};
use serde_json::{json, Value};

const PROBE: &str = "kit-probe";
const PEER: &str = "kit-peer";
const SUPPORT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support");

fn package(name: &str) -> &'static Package {
    static PROBE_PACKAGE: OnceLock<Package> = OnceLock::new();
    static PEER_PACKAGE: OnceLock<Package> = OnceLock::new();
    let slot = if name == PROBE {
        &PROBE_PACKAGE
    } else {
        &PEER_PACKAGE
    };
    slot.get_or_init(|| {
        let mut adapter = Adapter::new(SUPPORT, env!("CARGO_BIN_EXE_oxidepm-kit-probe"));
        if name == PEER {
            let mut manifest: Value = serde_json::from_str(&adapter.manifest).unwrap();
            manifest["name"] = json!(PEER);
            manifest["exec"] = json!("oxidepm-kit-peer");
            manifest["provides"]["verbs"][0]["name"] = json!("peer-probe");
            adapter.name = PEER.into();
            adapter.exec_name = "oxidepm-kit-peer".into();
            adapter.manifest = manifest.to_string();
        }
        adapter.package()
    })
}

fn import(env: &Env, name: &str) {
    let package = package(name);
    let archive = env.dir.path().join(format!("{name}.tar.gz"));
    fs::write(&archive, &package.archive).unwrap();
    let run = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(run.code, 0, "{}", run.all());
}

fn enable(env: &Env, name: &str) {
    let run = env.cli_raw(&[
        "adapter",
        "enable",
        name,
        "--accept",
        &package(name).fingerprint,
    ]);
    assert_eq!(run.code, 0, "{}\n{}", run.all(), env.daemon_stderr());
    assert!(
        wait_for(10, || adapter_info(env, name)["state"] == "ready"),
        "{}",
        env.daemon_stderr()
    );
}

fn adapter_info(env: &Env, name: &str) -> Value {
    let run = env.cli(&["--json", "adapter", "info", name]);
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str(&run.stdout).unwrap()
}

fn run_as_agent(env: &Env) -> Run {
    let out = Command::new(&core_bins().cli)
        .arg("probe")
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env("OXIDEPM_ACTOR", "ai:x")
        .current_dir(env.project())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn invoke(env: &Env, verb: &str, options: &[&str]) -> Run {
    let mut args = vec!["--json", verb];
    args.extend_from_slice(options);
    env.cli(&args)
}

fn result(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

fn refused(run: Run, message: &str) {
    assert_ne!(run.code, 0, "{}", run.all());
    assert!(run.all().contains(message), "{}", run.all());
}

fn approval_refused(run: Run, code: &str) {
    assert_ne!(run.code, 0, "{}", run.all());
    let reply: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(reply["result"]["code"], code, "{}", run.all());
}

fn approve(env: &Env, id: &str) {
    // script gives the approval CLI a controlling terminal and terminal input and output.
    let mut child = Command::new("script")
        .args([
            "-q",
            "-e",
            "-c",
            "exec \"$PROBE_CLI\" approvals approve \"$PROBE_APPROVAL\"",
            "/dev/null",
        ])
        .env("PROBE_CLI", &core_bins().cli)
        .env("PROBE_APPROVAL", id)
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env_remove("OXIDEPM_ACTOR")
        .current_dir(env.project())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"approve\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn fixture_manifest_declares_the_guarded_grant() {
    assert_guarded_manifest(
        format!("{SUPPORT}/manifest.json"),
        Allowances {
            required_enforcement: &[Enforce::FsRead, Enforce::FsWrite, Enforce::Spawn],
            ..Allowances::default()
        },
    );
}

#[test]
fn adapter_is_not_started_until_enabled() {
    let env = Env::bare(&[]);
    import(&env, PROBE);
    let started = env.adapter_state_dir(PROBE).join("started");

    assert_eq!(adapter_info(&env, PROBE)["enabled"], false);
    refused(
        env.cli_raw(&["adapter", "enable", PROBE]),
        "needs your consent",
    );
    assert_ne!(env.cli_raw(&["probe"]).code, 0);
    assert_eq!(adapter_info(&env, PROBE)["enabled"], false);
    assert!(!started.exists());

    enable(&env, PROBE);
    assert_eq!(fs::read(started).unwrap(), b"yes");
}

#[test]
fn ai_actor_cannot_run_a_guarded_verb() {
    let env = Env::bare(&[]);
    import(&env, PROBE);
    enable(&env, PROBE);
    let entered = env.adapter_state_dir(PROBE).join("entered");

    refused(run_as_agent(&env), "it is a caution verb");
    assert!(!entered.exists());
    assert_eq!(result(invoke(&env, "probe", &[]))["actor"], "human");
    assert_eq!(fs::read(entered).unwrap(), b"yes");
    let audit = Paths::new(&env.home).audit_log();
    assert!(wait_for(5, || {
        fs::read_to_string(&audit).is_ok_and(|log| {
            log.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|line| line["adapter"]["name"] == PROBE && line["adapter"]["event"] == "note")
        })
    }));
}

#[test]
fn approval_round_trip_is_single_use_and_digest_bound() {
    let env = Env::bare(&[]);
    import(&env, PROBE);
    enable(&env, PROBE);
    import(&env, PEER);
    enable(&env, PEER);

    let requested = result(invoke(&env, "probe", &["request"]));
    let id = requested["id"].as_str().unwrap();
    let digest = digest_hex(b"sample contents");
    assert!(valid_id(id));
    assert_eq!(requested["requester"], "adapter:kit-probe");
    assert_eq!(requested["state"], "pending");
    assert_eq!(requested["kind"], "probe.publish");
    assert_eq!(requested["subject"], "sample release");
    assert_eq!(requested["subject_sha256"], digest);
    assert_eq!(result(invoke(&env, "probe", &["show", id])), requested);
    approval_refused(
        invoke(&env, "peer-probe", &["show", id]),
        "E_APPROVAL_NOT_FOUND",
    );

    approve(&env, id);
    let approved = result(invoke(&env, "probe", &["show", id]));
    assert_eq!(approved["state"], "approved");
    assert_eq!(approved["decider"], "human:cli");

    let wrong_digest = digest_hex(b"different contents");
    approval_refused(
        invoke(&env, "probe", &["consume", id, &wrong_digest]),
        "E_APPROVAL_CONFLICT",
    );
    assert_eq!(
        result(invoke(&env, "probe", &["show", id]))["state"],
        "approved"
    );
    let consumed = result(invoke(&env, "probe", &["consume", id, &digest]));
    assert_eq!(consumed["state"], "consumed");
    assert_eq!(consumed["id"], id);
    approval_refused(
        invoke(&env, "probe", &["consume", id, &digest]),
        "E_APPROVAL_CONFLICT",
    );

    let pending = result(invoke(&env, "probe", &["request"]));
    let id = pending["id"].as_str().unwrap();
    let cancelled = result(invoke(&env, "probe", &["cancel", id]));
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(cancelled["id"], id);
}
