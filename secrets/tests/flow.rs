mod support;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Utc};
use oxidepm_adapter_kit::{scrub::digest_hex, state::StateDir};
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
use serde_json::{json, Value};
use support::{assert_confined, enable, import};

const NAME: &str = "secrets";
const PURPOSE: &str = "Read fixture metadata";
const POLICY: &str = r#"
[secret.Build]
backend = "envfile"
key = "/fixture/values.env#TOKEN"
purpose = "Read fixture metadata"
apps = ["build-job"]
exec = ["/opt/fixture", "fixture-argv-marker"]
ttl_secs = 90
max_uses = 2
"#;

fn setup() -> Option<Env> {
    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-secrets"),
    );
    let (env, fingerprint) = import(&adapter);
    let enabled = enable(&env, NAME, &fingerprint);
    if !env.rpc(json!({"type": "daemon_status"}))["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap()
    {
        assert_ne!(enabled.code, 0, "{}", enabled.all());
        assert!(
            enabled
                .all()
                .contains("requires the sandbox to enforce network"),
            "{}",
            enabled.all()
        );
        assert_eq!(support::info(&env, NAME)["enabled"], false);
        return None;
    }
    assert_eq!(enabled.code, 0, "{}", enabled.all());
    assert_confined(&env, NAME);
    write_policy(&env, POLICY);
    Some(env)
}

fn write_policy(env: &Env, policy: &str) {
    StateDir::open(env.adapter_state_dir(NAME))
        .unwrap()
        .write_private("policy.toml", policy.as_bytes())
        .unwrap();
}

fn invoke(env: &Env, args: &[&str]) -> Run {
    let mut command = vec!["--json", NAME];
    command.extend_from_slice(args);
    env.cli_raw(&command)
}

fn result(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

#[test]
fn request_creates_one_approval_bound_to_the_digest() {
    let Some(env) = setup() else { return };
    let request = result(invoke(
        &env,
        &[
            "request",
            "Build",
            "--purpose",
            PURPOSE,
            "--run",
            "--ttl",
            "120",
        ],
    ));
    let id = request["requests"][0]["id"].as_str().unwrap();
    let approval = approval(&env, id);
    let policy = digest_hex(POLICY.as_bytes());
    let exec = digest_hex(br#"["/opt/fixture","fixture-argv-marker"]"#);
    let bound = digest_hex(format!("secrets.use|Build|run|{PURPOSE}|{policy}|{exec}").as_bytes());
    assert_eq!(approval["subject_sha256"], bound);
    assert_eq!(
        approval["expires_at"]
            .as_str()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .unwrap()
            - approval["created_at"]
                .as_str()
                .unwrap()
                .parse::<DateTime<Utc>>()
                .unwrap(),
        chrono::TimeDelta::seconds(90),
    );
    assert_eq!(request["requests"].as_array().unwrap().len(), 1);
    assert_eq!(inbox(&env).len(), 1);
    assert_eq!(
        request["requests"][0]["next"],
        json!([
            format!("oxidepm approvals show {id}"),
            format!("oxidepm approvals approve {id}"),
            format!("oxidepm secrets use {id}"),
        ])
    );
    assert_eq!(approval["requester"], "adapter:secrets");
    assert_eq!(approval["kind"], "secrets.use");
    assert_eq!(approval["subject"], "Build for run");
    assert_eq!(approval["purpose"], PURPOSE);
    assert_eq!(approval["state"], "pending");
}

fn id(env: &Env, extra: &[&str]) -> String {
    let mut args = vec!["request", "Build", "--purpose", PURPOSE, "--run"];
    args.extend_from_slice(extra);
    result(invoke(env, &args))["requests"][0]["id"]
        .as_str()
        .unwrap()
        .into()
}

fn approval(env: &Env, id: &str) -> Value {
    env.rpc(json!({"type": "approval.show", "id": id}))["approval"].clone()
}

fn inbox(env: &Env) -> Vec<Value> {
    env.rpc(json!({"type": "approval.list"}))["approvals"]
        .as_array()
        .unwrap()
        .clone()
}

fn status(env: &Env) -> Vec<Value> {
    result(invoke(env, &["status"]))["requests"]
        .as_array()
        .unwrap()
        .clone()
}

fn uses(env: &Env) -> Value {
    serde_json::from_slice(&fs::read(env.adapter_state_dir(NAME).join("uses.json")).unwrap())
        .unwrap()
}

fn refused(run: Run, code: &str) {
    assert_ne!(run.code, 0, "{}", run.all());
    let value: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(value["result"]["code"], code, "{}", run.all());
}

fn approve(env: &Env, id: &str) {
    let (mut master_fd, mut slave_fd) = (-1, -1);
    // SAFETY: both output pointers refer to initialized integers.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        },
        0
    );
    // SAFETY: openpty returned two owned descriptors.
    let (mut master, slave) =
        unsafe { (File::from_raw_fd(master_fd), File::from_raw_fd(slave_fd)) };
    let mut command = Command::new(&core_bins().cli);
    command
        .args(["approvals", "approve", id])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env_remove("OXIDEPM_ACTOR")
        .current_dir(env.project())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave))
        .stderr(Stdio::piped());
    // SAFETY: setsid and ioctl run in the child before exec on its configured stdin.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    master.write_all(b"approve\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn denied_request_creates_no_approval() {
    let Some(env) = setup() else { return };
    for args in [
        &["request", "Build", "--purpose", "Wrong purpose", "--run"][..],
        &[
            "request",
            "Build",
            "--purpose",
            PURPOSE,
            "--app",
            "another-app",
        ],
        &[
            "request",
            "Build",
            "--purpose",
            PURPOSE,
            "--run",
            "--count",
            "3",
        ],
    ] {
        refused(invoke(&env, args), "denied");
    }
    assert!(inbox(&env).is_empty());
    assert_eq!(uses(&env)["audit"], json!(vec!["request denied: Build"; 3]));
}

#[test]
fn unapproved_request_cannot_be_used() {
    let Some(env) = setup() else { return };
    let id = id(&env, &[]);
    refused(invoke(&env, &["use", &id]), "not_approved");
    assert_eq!(approval(&env, &id)["state"], "pending");
    assert_eq!(status(&env)[0]["state"], "pending");
    assert_eq!(uses(&env)["batches"][0]["used"], 0);
}

#[test]
fn approved_request_is_consumed_once_and_counted() {
    let Some(env) = setup() else { return };
    let id = id(&env, &[]);
    approve(&env, &id);
    assert_eq!(status(&env)[0]["state"], "approved");
    let used = result(invoke(&env, &["use", &id]));
    assert_eq!(
        used,
        json!({"id": id, "name": "Build", "target": "run", "state": "consumed", "use": 1, "total": 1})
    );
    assert_eq!(approval(&env, &id)["state"], "consumed");
    assert!(status(&env).is_empty());
    let note = format!("used Build by run (approval {id}, use 1 of 1)");
    assert!(uses(&env)["audit"]
        .as_array()
        .unwrap()
        .contains(&json!(note)));
}

#[test]
fn second_use_of_the_same_approval_fails() {
    let Some(env) = setup() else { return };
    let id = id(&env, &[]);
    approve(&env, &id);
    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(|| invoke(&env, &["use", &id]));
        let second = invoke(&env, &["use", &id]);
        (first.join().unwrap(), second)
    });
    let (ok, repeat) = if first.code == 0 {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(result(ok)["use"], 1);
    refused(repeat, "unknown_grant");
    let log = uses(&env);
    assert_eq!(
        log["audit"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|note| note.as_str().unwrap().starts_with("used "))
            .count(),
        1
    );
}

#[test]
fn policy_edit_voids_pending_approvals() {
    let Some(env) = setup() else { return };
    let pending = id(&env, &[]);
    let approved = id(&env, &[]);
    approve(&env, &approved);
    write_policy(&env, &POLICY.replace("ttl_secs = 90", "ttl_secs = 80"));
    for id in [&pending, &approved] {
        let run = invoke(&env, &["use", id]);
        assert!(run.all().contains("policy changed since the request"));
        refused(run, "policy_changed");
    }
    assert_eq!(approval(&env, &pending)["state"], "cancelled");
    assert_eq!(approval(&env, &approved)["state"], "approved");
    assert!(status(&env).is_empty());
    write_policy(&env, POLICY);
    refused(invoke(&env, &["use", &approved]), "unknown_grant");
}

#[test]
fn expired_request_is_dropped() {
    let Some(env) = setup() else { return };
    let id = id(&env, &["--ttl", "1"]);
    assert!(wait_for(5, || approval(&env, &id)["state"] == "expired"));
    assert!(status(&env).is_empty());
    assert_eq!(uses(&env)["batches"], json!([]));
    refused(invoke(&env, &["use", &id]), "unknown_grant");
}

struct Restarted(Child);

impl Drop for Restarted {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn restart(env: &Env) -> Restarted {
    let stopped = env.cli_raw(&["kill"]);
    assert_eq!(stopped.code, 0, "{}", stopped.all());
    let socket = env.home.join("daemon.sock");
    assert!(wait_for(10, || UnixStream::connect(&socket).is_err()));
    let stderr = File::create(env.home.join("restart.stderr")).unwrap();
    let child = Command::new(&core_bins().daemon)
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    let mut daemon = Restarted(child);
    assert!(wait_for(15, || {
        assert!(
            daemon.0.try_wait().unwrap().is_none(),
            "{}",
            fs::read_to_string(env.home.join("restart.stderr")).unwrap()
        );
        UnixStream::connect(&socket).is_ok()
    }));
    daemon
}

#[test]
fn pending_requests_survive_adapter_and_daemon_restart() {
    let Some(env) = setup() else { return };
    let id = id(&env, &[]);
    let before = status(&env);
    let _restarted = restart(&env);
    assert_eq!(status(&env), before);
    assert_eq!(approval(&env, &id)["state"], "pending");
    approve(&env, &id);
    assert_eq!(result(invoke(&env, &["use", &id]))["state"], "consumed");
}

#[test]
fn audit_and_status_never_contain_values_argv_or_purpose_text() {
    let Some(env) = setup() else { return };
    let state_dir = env.adapter_state_dir(NAME);
    let source = state_dir.join("fixture.env");
    StateDir::open(&state_dir)
        .unwrap()
        .write_private("fixture.env", b"TOKEN=fixture-value-marker\n")
        .unwrap();
    write_policy(
        &env,
        &POLICY.replace("/fixture/values.env", source.to_str().unwrap()),
    );
    refused(
        invoke(
            &env,
            &[
                "request",
                "Build",
                "--purpose",
                "fixture-denial-marker",
                "--run",
            ],
        ),
        "denied",
    );
    let id = id(&env, &[]);
    let pending = invoke(&env, &["status"]);
    refused(invoke(&env, &["use", &id]), "not_approved");
    approve(&env, &id);
    let approved = invoke(&env, &["status"]);
    result(invoke(&env, &["use", &id]));
    let after = invoke(&env, &["status"]);
    for run in [&pending, &approved, &after] {
        assert_eq!(run.code, 0, "{}", run.all());
    }
    assert!(pending.stdout.contains(&id));
    let audit = env.home.join("audit");
    assert!(wait_for(5, || {
        fs::read_to_string(audit.join("audit.jsonl"))
            .unwrap()
            .contains("Adapter reported a note")
    }));
    let mut artifacts = vec![
        pending.all(),
        approved.all(),
        after.all(),
        uses(&env).to_string(),
    ];
    for entry in fs::read_dir(audit).unwrap() {
        artifacts.push(fs::read_to_string(entry.unwrap().path()).unwrap());
    }
    for text in &artifacts {
        for marker in [
            "fixture-value-marker",
            "fixture-argv-marker",
            PURPOSE,
            "fixture-denial-marker",
        ] {
            assert!(
                !text.contains(marker),
                "a private marker reached an audit or status artifact"
            );
        }
    }
}

fn agent_rpc(env: &Env, request: Value) -> Value {
    let mut socket = UnixStream::connect(env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let envelope = json!({
        "protocol": 2, "request_id": "secrets-test", "actor": "ai:fixture", "request": request,
    });
    writeln!(socket, "{envelope}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    serde_json::from_str::<Value>(&line).unwrap()["response"].clone()
}

#[test]
fn ai_actor_is_refused() {
    let Some(env) = setup() else { return };
    let id = id(&env, &[]);
    for args in [
        &["status"][..],
        &["list"],
        &["policy", "check"],
        &["request", "Build", "--purpose", PURPOSE, "--run"],
        &["use", &id],
        &["cancel", &id],
    ] {
        let answer = agent_rpc(
            &env,
            json!({
                "type": "adapter", "op": "invoke", "verb": NAME, "cwd": env.project(), "argv": args,
            }),
        );
        assert_eq!(answer["code"], "E_POLICY_DENIED", "{answer}");
    }
    assert_eq!(approval(&env, &id)["state"], "pending");
    assert_eq!(inbox(&env).len(), 1);
}

#[test]
fn another_adapters_approval_id_is_refused() {
    let Some(env) = setup() else { return };
    let own_id = id(&env, &[]);
    let own = approval(&env, &own_id);
    let name = "secrets-source-probe";
    let mut adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-secrets-source-probe"),
    );
    adapter.name = name.into();
    adapter.exec_name = "oxidepm-secrets-source-probe".into();
    let mut manifest: Value = serde_json::from_str(&adapter.manifest).unwrap();
    manifest["name"] = json!(name);
    manifest["exec"] = json!("oxidepm-secrets-source-probe");
    manifest["provides"]["verbs"][0]["name"] = json!(name);
    adapter.manifest = manifest.to_string();
    let package = adapter.package();
    let archive = env.dir.path().join("probe.tar.gz");
    fs::write(&archive, &package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());
    let enabled = enable(&env, name, &package.fingerprint);
    assert_eq!(enabled.code, 0, "{}", enabled.all());
    let foreign = result(env.cli_raw(&[
        "--json",
        name,
        "request-approval",
        own["subject_sha256"].as_str().unwrap(),
    ]));
    let foreign_id = foreign["id"].as_str().unwrap();
    let row = approval(&env, foreign_id);
    assert_eq!(row["requester"], "adapter:secrets-source-probe");
    for field in ["kind", "subject", "subject_sha256"] {
        assert_eq!(row[field], own[field]);
    }
    approve(&env, foreign_id);
    refused(invoke(&env, &["use", foreign_id]), "unknown_grant");
    refused(invoke(&env, &["cancel", foreign_id]), "unknown_grant");
    assert_eq!(approval(&env, foreign_id)["state"], "approved");
    assert_eq!(status(&env).len(), 1);
}

#[test]
fn explicit_count_creates_independent_single_use_approvals() {
    let Some(env) = setup() else { return };
    let batch = result(invoke(
        &env,
        &[
            "request",
            "Build",
            "--purpose",
            PURPOSE,
            "--run",
            "--count",
            "2",
        ],
    ));
    let requests = batch["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    let first = requests[0]["id"].as_str().unwrap();
    let second = requests[1]["id"].as_str().unwrap();
    assert_ne!(first, second);
    approve(&env, second);
    let used = result(invoke(&env, &["use", second]));
    assert_eq!(used["use"], 1);
    assert_eq!(used["total"], 2);
    assert_eq!(uses(&env)["batches"][0]["used"], 1);
    refused(invoke(&env, &["use", first]), "not_approved");
    approve(&env, first);
    let used = result(invoke(&env, &["use", first]));
    assert_eq!(used["use"], 2);
    assert_eq!(used["total"], 2);
    assert!(status(&env).is_empty());
    assert_eq!(inbox(&env).len(), 2);
}

#[test]
fn cancel_revokes_pending_and_approved_requests() {
    let Some(env) = setup() else { return };
    let pending = id(&env, &[]);
    let approved = id(&env, &[]);
    approve(&env, &approved);
    for id in [&pending, &approved] {
        assert_eq!(result(invoke(&env, &["cancel", id]))["state"], "cancelled");
        refused(invoke(&env, &["use", id]), "unknown_grant");
    }
    assert_eq!(approval(&env, &pending)["state"], "cancelled");
    assert_eq!(approval(&env, &approved)["state"], "approved");
    assert!(status(&env).is_empty());
}

#[test]
fn dry_runs_leave_requests_and_approvals_unchanged() {
    let Some(env) = setup() else { return };
    let id = id(&env, &[]);
    approve(&env, &id);
    let before = uses(&env);
    for args in [
        &["request", "Build", "--purpose", PURPOSE, "--run"][..],
        &["use", &id],
        &["cancel", &id],
    ] {
        let mut command = vec!["--json", "--dry-run", NAME];
        command.extend_from_slice(args);
        refused(env.cli_raw(&command), "live_required");
    }
    let status = result(env.cli_raw(&["--json", "--dry-run", NAME, "status"]));
    assert_eq!(status["requests"][0]["state"], "approved");
    assert_eq!(approval(&env, &id)["state"], "approved");
    assert_eq!(inbox(&env).len(), 1);
    assert_eq!(uses(&env), before);
}

#[test]
fn app_request_binds_the_registered_app_id_and_exact_tags() {
    let Some(env) = setup() else { return };
    let policy = POLICY.replace("apps = [\"build-job\"]", "apps = [\"@Build\"]");
    write_policy(&env, &policy);
    let args = [
        "request",
        "Build",
        "--purpose",
        PURPOSE,
        "--app",
        "build-job",
    ];
    refused(invoke(&env, &args), "denied");
    let run = env.cli_raw(&[
        "start",
        "/bin/true",
        "--name",
        "build-job",
        "--tag",
        "Build",
        "--no-autorestart",
    ]);
    assert_eq!(run.code, 0, "{}", run.all());
    let app = env.app("build-job").unwrap();
    let app_id = app["spec"]["id"].as_u64().unwrap();
    let row = result(invoke(&env, &args));
    let id = row["requests"][0]["id"].as_str().unwrap();
    let approved = approval(&env, id);
    let policy_digest = digest_hex(policy.as_bytes());
    let expected = digest_hex(
        format!("secrets.use|Build|app:build-job:{app_id}|{PURPOSE}|{policy_digest}|").as_bytes(),
    );
    assert_eq!(approved["subject_sha256"], expected);
    assert_eq!(approved["subject"], "Build for build-job");
    approve(&env, id);
    let used = result(invoke(&env, &["use", id]));
    assert_eq!(used["target"], "build-job");
}

#[test]
fn an_interrupted_claim_is_accounted_for_once_after_restart() {
    let Some(env) = setup() else { return };
    let id = id(&env, &[]);
    let mut intent = uses(&env);
    intent["batches"][0]["grants"][0]["claiming"] = json!(true);
    approve(&env, &id);
    assert_eq!(result(invoke(&env, &["use", &id]))["use"], 1);

    // Restore the durable intent that would remain if the adapter had exited
    // between the daemon's consume and the local accounting write.
    StateDir::open(env.adapter_state_dir(NAME))
        .unwrap()
        .write_private("uses.json", &serde_json::to_vec(&intent).unwrap())
        .unwrap();
    let _restarted = restart(&env);
    assert!(status(&env).is_empty());
    refused(invoke(&env, &["use", &id]), "unknown_grant");
    let note = format!("used Build by run (approval {id}, use 1 of 1)");
    assert_eq!(
        uses(&env)["audit"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| **entry == note)
            .count(),
        1
    );
}
