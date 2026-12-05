use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;

use oxidepm_runtime_testkit::{Adapter, Env, Run};
use serde_json::{json, Value};

const HOST: &str = "remote-fixture.invalid";
const PREVIOUS: &str = "0123456789abcdef0123456789abcdef01234567";

fn adapter() -> Adapter {
    Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-runs-remote"),
    )
}

fn install(env: &Env, adapter: &Adapter) -> bool {
    let package = adapter.package();
    let archive = env.dir.path().join("runs-remote.tar.gz");
    fs::write(&archive, package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());

    let enabled = env.cli_raw(&[
        "adapter",
        "enable",
        "runs-remote",
        "--accept",
        &package.fingerprint,
    ]);
    if enabled.code != 0
        && enabled.stderr.lines().any(|line| {
            (line.contains("requires the sandbox to enforce")
                && line.contains("which this machine cannot"))
                || line.contains("this system cannot enforce")
        })
    {
        skip(&enabled.stderr);
        return false;
    }
    assert_eq!(
        enabled.code,
        0,
        "{}\n{}",
        enabled.all(),
        env.daemon_stderr()
    );
    true
}

fn skip(reason: &str) {
    writeln!(
        io::stderr().lock(),
        "Skipping runs-remote sandbox test. {reason}"
    )
    .unwrap();
}

fn result(run: &Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()))["result"]
        .clone()
}

#[test]
fn the_shipped_grant_enables_and_relays_a_plan() {
    let socket_dir = tempfile::tempdir().unwrap();
    let socket = socket_dir.path().join("agent.sock");
    let _agent = UnixListener::bind(&socket).unwrap();
    let env = Env::bare(&[("SSH_AUTH_SOCK", socket.to_str().unwrap())]);
    let status = env.rpc(json!({"type": "daemon_status"}));
    if !status["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap()
    {
        skip(&format!(
            "The daemon reports Landlock ABI {} without pathname socket enforcement.",
            status["sandbox"]["landlock_abi"]
        ));
        return;
    }
    if !install(&env, &adapter()) {
        return;
    }
    let plan = result(&env.cli_raw(&["--json", "runs-remote", "deploy", HOST, "--branch", "main"]));
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["steps"][0]["command"], "git pull origin -- 'main'");
    assert!(!env
        .adapter_state_dir("runs-remote")
        .join("runs/records.jsonl")
        .exists());
    let info = env.cli_raw(&["--json", "adapter", "info", "runs-remote"]);
    assert_eq!(info.code, 0, "{}", info.all());
    let info: Value = serde_json::from_str(&info.stdout).unwrap();
    assert_eq!(
        info["grant"]["connect_env_socket"],
        json!(["SSH_AUTH_SOCK"])
    );
    assert_eq!(
        info["grant"]["spawn"],
        json!({"mode": "named", "names": ["ssh", "rsync", "curl"]})
    );
}

#[test]
fn relayed_plan_diff_and_approval_request_use_only_fixture_ssh() {
    let shim_dir = tempfile::tempdir().unwrap();
    let env = Env::bare(&[("PATH", shim_dir.path().to_str().unwrap())]);
    let state = env.adapter_state_dir("runs-remote");
    let log = state.join("ssh-argv");
    let shim = shim_dir.path().join("ssh");
    fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
for command; do :; done
case "$command" in
    *"git rev-parse HEAD") printf '%s\n' '{}' ;;
    *"git status --porcelain" | *"git status --short") ;;
    *"git log --oneline --no-decorate -n 5") printf '%s\n' 'abc123 latest' ;;
    *"git diff --stat HEAD") printf '%s\n' ' file | 1 +' ;;
    *) printf '%s\n' 'unexpected remote command' >&2; exit 5 ;;
esac
"#,
            log.display(),
            PREVIOUS,
        ),
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

    // The fixture passes a PATH for its shell shim and needs no network or agent socket.
    let mut adapter = adapter();
    let mut manifest: Value = serde_json::from_str(&adapter.manifest).unwrap();
    manifest["permissions"]["env_pass"] = json!(["PATH", "SSH_AUTH_SOCK", "HOME"]);
    manifest["permissions"]["spawn"] = json!({"mode": "any"});
    manifest["permissions"]["network"] = json!({"mode": "none"});
    adapter.manifest = manifest.to_string();
    if !install(&env, &adapter) {
        return;
    }

    let deploy = ["--json", "runs-remote", "deploy", HOST, "--branch", "main"];
    let plan = result(&env.cli_raw(&deploy));
    assert_eq!(plan["dry_run"], true);
    assert!(plan["plan_digest"].is_string());
    assert!(!log.exists());

    let diff = result(&env.cli_raw(&["--json", "runs-remote", "diff", HOST]));
    assert_eq!(diff["steps"][0]["stdout"], "abc123 latest\n");
    assert_eq!(diff["steps"][2]["stdout"], " file | 1 +\n");
    let reads = fs::read_to_string(&log).unwrap();
    assert_eq!(reads.lines().count(), 3);
    for line in reads.lines() {
        assert!(
            line.starts_with(&format!(
                "-o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=yes -a -- {HOST} "
            )),
            "{line}"
        );
    }

    let dry = result(&env.cli_raw(&["--json", "--dry-run", "runs-remote", "diff", HOST]));
    assert_eq!(dry["dry_run"], true);
    assert_eq!(fs::read_to_string(&log).unwrap(), reads);

    let pending = result(&env.cli_raw(&[&deploy[..], &["--request"]].concat()));
    assert_eq!(pending["previous_commit"], PREVIOUS);
    let id = pending["approval_id"].as_str().unwrap();
    let inbox = env.rpc(json!({"type": "approval.show", "id": id}));
    assert_eq!(inbox["approval"]["state"], "pending");
    assert_eq!(inbox["approval"]["requester"], "adapter:runs-remote");
    assert_eq!(inbox["approval"]["subject_sha256"], pending["plan_digest"]);

    let consume = env.cli_raw(&[&deploy[..], &["--approval", id]].concat());
    assert_ne!(consume.code, 0, "{}", consume.all());
    let error: Value = serde_json::from_str(&consume.stdout).unwrap();
    assert!(error["result"]["error"]
        .as_str()
        .unwrap()
        .contains("E_APPROVAL_CONFLICT"));
    let reads = fs::read_to_string(log).unwrap();
    assert_eq!(reads.lines().count(), 7, "{reads}");
    assert!(!reads.contains("git pull"), "{reads}");
    assert!(!state.join("runs/records.jsonl").exists());
}
