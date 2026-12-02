use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use oxidepm_core::approval::{payload_digest, valid_id};
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
use serde_json::{json, Value};

const KIND: &str = "guard.freeze_override";
const REASON: &str = "Finish the scheduled build";
const SUBJECT: &str = "gate freeze override for 5 min";
const RAM_FREEZE: &str = "[floors]\nram_available_min_bytes = 9223372036854775807";
const DISK_FREEZE: &str = "[mounts]\nscratch = '/proc/meminfo'\n[floors]\nram_available_min_bytes = 9223372036854775807\n[floors.disk_free_min_bytes]\nscratch = 1000";

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            // SAFETY: This child belongs to the fixture and has not been reaped.
            unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
            if !wait_for(8, || matches!(self.0.try_wait(), Ok(Some(_)))) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
}

struct Fixture {
    _daemon: Daemon,
    env: Env,
}

impl Fixture {
    fn new(floors: &str) -> Self {
        let mut env = Env::bare(&[]);
        let socket = env.home.join("daemon.sock");
        // The basic fixture starts immediately. Restart it with the approval setting.
        fs::write(
            env.home.join("daemon.toml"),
            "approval_allow_noninteractive = true\n",
        )
        .unwrap();
        // SAFETY: This is the daemon owned by the fixture.
        assert_eq!(
            unsafe { libc::kill(env.daemon_pid() as i32, libc::SIGTERM) },
            0
        );
        let lock = oxidepm_core::Paths::new(&env.home).lock();
        assert!(
            wait_for(15, || !socket.exists()
                && File::open(&lock).unwrap().try_lock().is_ok()),
            "{}",
            env.daemon_stderr()
        );
        let stderr = File::create(env.home.join("approval-daemon.stderr")).unwrap();
        let mut command = Command::new(&core_bins().daemon);
        command
            .env("HOME", &env.home)
            .env("OXIDEPM_HOME", &env.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        let daemon = Daemon(command.spawn().unwrap());
        assert!(
            wait_for(30, || UnixStream::connect(&socket).is_ok()),
            "{}",
            fs::read_to_string(env.home.join("approval-daemon.stderr")).unwrap()
        );
        fs::write(
            env.adapter_state_dir("guard").join("config.toml"),
            format!(
                "sample_interval_seconds = 1\nminimum_dwell_seconds = 1\n\
                 [slot_rules.build]\nmin_slots = 0\nmax_slots = 4\nthrottle_slots = 2\n\
                 [slot_rules.other]\nmin_slots = 0\nmax_slots = 1\n\
                 [gate]\ntick_ms = 50\n{floors}\n"
            ),
        )
        .unwrap();
        env.install(&Adapter::new(
            env!("CARGO_MANIFEST_DIR"),
            env!("CARGO_BIN_EXE_oxidepm-guard"),
        ));
        if !floors.is_empty() {
            let path = env.adapter_state_dir("guard").join("status.v1.json");
            assert!(wait_for(10, || {
                fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .is_some_and(|status| {
                        status["state"] == "freeze"
                            && (floors != DISK_FREEZE
                                || status["metrics"]["disk_free_bytes.scratch"]["critical"] == true)
                    })
            }));
        }
        Self {
            _daemon: daemon,
            env,
        }
    }

    fn cli(&self, args: &[&str]) -> Run {
        let mut command = vec!["guard", "override"];
        command.extend_from_slice(args);
        self.env.cli(&command)
    }

    fn request(&self) -> String {
        let run = self.cli(&["request", "--minutes", "5", "--reason", REASON]);
        assert_eq!(run.code, 0, "{}", run.all());
        let id = run
            .stdout
            .lines()
            .next()
            .unwrap()
            .strip_prefix("approval=")
            .unwrap();
        assert!(valid_id(id), "{}", run.all());
        assert!(run
            .stdout
            .lines()
            .any(|line| line == format!("oxidepm approvals approve {id}")));
        id.to_owned()
    }

    fn apply(&self, id: &str) -> Run {
        self.cli(&["apply", id])
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.state_path()).unwrap()).unwrap()
    }

    fn state_path(&self) -> std::path::PathBuf {
        self.env.adapter_state_dir("guard").join("overrides.json")
    }

    fn decide(&self, id: &str, decision: &str) {
        let reply = self
            .env
            .rpc(json!({"type":"approval.decide","id":id,"decision":decision}));
        assert_eq!(reply["type"], "approval", "{reply}");
    }

    fn acquire(&self, project: &str, class: &str, weight: &str) -> Run {
        self.env.cli(&[
            "guard",
            "gate",
            "acquire",
            "--project",
            project,
            "--class",
            class,
            "--weight",
            weight,
        ])
    }

    fn replace_state(&self, state: &Value) {
        let fingerprint = self.env.adapter_info()["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned();
        let disabled = self.env.cli(&["adapter", "disable", "guard"]);
        assert_eq!(disabled.code, 0, "{}", disabled.all());
        fs::write(self.state_path(), state.to_string()).unwrap();
        let enabled = self
            .env
            .cli(&["adapter", "enable", "guard", "--accept", &fingerprint]);
        assert_eq!(enabled.code, 0, "{}", enabled.all());
    }

    fn notes(&self) -> usize {
        fs::read_to_string(self.env.home.join("audit/audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["adapter"]["name"] == "guard" && line["phase"] == "note")
            .count()
    }
}

fn refused(run: Run, code: &str) {
    assert_eq!(run.code, 2, "{}", run.all());
    assert!(run.stderr.contains(code), "{}", run.all());
}

fn assert_frozen(run: Run) {
    assert_eq!(run.code, 10, "{}", run.all());
    assert!(
        run.stdout.contains("reason=machine_frozen"),
        "{}",
        run.all()
    );
}

#[test]
fn a_person_approves_one_use_at_throttled_capacity() {
    let fixture = Fixture::new(RAM_FREEZE);
    let id = fixture.request();
    let response = fixture
        .env
        .rpc(json!({"type":"approval.list","state":"pending"}));
    let rows = response["approvals"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{response}");
    let pending = fixture.state();
    let requested_at = pending["pending"][&id]["requested_at"].as_str().unwrap();
    let canonical = format!(r#"{{"kind":"{KIND}","minutes":5,"requested_at":"{requested_at}"}}"#);
    let row = &rows[0];
    assert_eq!(row["id"], id);
    assert_eq!(row["requester"], "adapter:guard");
    assert_eq!(row["kind"], KIND);
    assert_eq!(row["subject"], SUBJECT);
    assert_eq!(row["purpose"], REASON);
    assert_eq!(row["subject_sha256"], payload_digest(&canonical));
    let created: chrono::DateTime<chrono::Utc> =
        row["created_at"].as_str().unwrap().parse().unwrap();
    let expires: chrono::DateTime<chrono::Utc> =
        row["expires_at"].as_str().unwrap().parse().unwrap();
    assert_eq!((expires - created).num_seconds(), 600);
    assert!(wait_for(5, || fixture.notes() == 1));
    refused(fixture.apply(&id), "E_GUARD_APPROVAL_PENDING");
    assert_eq!(fixture.state(), pending);
    assert_frozen(fixture.acquire("first", "build", "2"));
    fixture.decide(&id, "approve");
    let applied = fixture.apply(&id);
    assert_eq!(applied.code, 0, "{}", applied.all());
    assert_eq!(fixture.state()["active"]["approval_id"], id);
    assert!(wait_for(5, || fixture.notes() == 3));
    assert_eq!(
        fixture.env.rpc(json!({"type":"approval.show","id":id}))["approval"]["state"],
        "consumed"
    );

    let queued = fixture.acquire("second", "build", "1");
    assert_eq!(queued.code, 10, "{}", queued.all());
    assert!(
        queued.stdout.contains("reason=waiting_for_slots"),
        "{}",
        queued.all()
    );
    let queue = fixture.env.cli(&["guard", "gate", "queue", "--json"]);
    let queue: Value = serde_json::from_str(&queue.stdout).unwrap();
    assert_eq!(queue["result"]["running"][0]["project"], "first", "{queue}");
    let ceiling = fixture.acquire("third", "other", "1");
    assert_eq!(ceiling.code, 0, "{}", ceiling.all());
    assert_eq!(fixture.notes(), 3);

    let cancelled = fixture.cli(&["cancel"]);
    assert_eq!(cancelled.code, 0, "{}", cancelled.all());
    assert!(fixture.state()["active"].is_null());
    refused(fixture.apply(&id), "E_GUARD_APPROVAL_USED");
    assert_frozen(fixture.acquire("fourth", "other", "1"));
}

#[test]
fn the_agent_socket_cannot_approve_an_override() {
    let fixture = Fixture::new(RAM_FREEZE);
    let id = fixture.request();
    let mut socket = UnixStream::connect(fixture.env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let request = json!({
        "protocol":2, "request_id":"decision", "actor":"human:operator",
        "request":{"type":"approval.decide","id":id,"decision":"approve"}
    });
    writeln!(socket, "{request}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["response"]["code"], "E_POLICY_DENIED", "{reply}");
    refused(fixture.apply(&id), "E_GUARD_APPROVAL_PENDING");
    assert!(fixture.state()["active"].is_null());
    assert_frozen(fixture.acquire("first", "build", "1"));
}

#[test]
fn a_disk_freeze_still_blocks_grants() {
    let fixture = Fixture::new(DISK_FREEZE);
    let id = fixture.request();
    fixture.decide(&id, "approve");
    let applied = fixture.apply(&id);
    assert_eq!(applied.code, 0, "{}", applied.all());
    assert_frozen(fixture.acquire("first", "build", "1"));
}

#[test]
fn changing_the_requested_minutes_refuses_the_approval() {
    let fixture = Fixture::new(RAM_FREEZE);
    let id = fixture.request();
    fixture.decide(&id, "approve");
    let mut state = fixture.state();
    state["pending"][&id]["minutes"] = json!(6);
    fixture.replace_state(&state);
    refused(fixture.apply(&id), "E_GUARD_APPROVAL_CONFLICT");
    assert_eq!(
        fixture.env.rpc(json!({"type":"approval.show","id":id}))["approval"]["state"],
        "approved"
    );
    assert!(fixture.state()["active"].is_null());
    assert_frozen(fixture.acquire("first", "build", "1"));
}

#[test]
fn a_one_second_approval_expires_before_it_can_be_applied() {
    let fixture = Fixture::new(RAM_FREEZE);
    let original = fixture.request();
    let mut state = fixture.state();
    let mut pending = state["pending"]
        .as_object_mut()
        .unwrap()
        .remove(&original)
        .unwrap();
    let requested_at = pending["requested_at"].as_str().unwrap();
    // Address the fixture request to Guard so it can observe the short-lived row.
    let reply = fixture.env.rpc(json!({
        "type":"approval.request", "kind":KIND, "subject":SUBJECT, "purpose":REASON,
        "handler":"guard", "ttl_secs":1,
        "payload":format!(r#"{{"kind":"{KIND}","minutes":5,"requested_at":"{requested_at}"}}"#),
    }));
    assert_eq!(reply["type"], "approval", "{reply}");
    let row = &reply["approval"];
    let id = row["id"].as_str().unwrap();
    fixture.decide(id, "approve");
    pending["expires_at"] = row["expires_at"].clone();
    state["pending"][id] = pending;
    fixture.replace_state(&state);
    assert!(wait_for(5, || {
        fixture.env.rpc(json!({"type":"approval.show","id":id}))["approval"]["state"] == "expired"
    }));
    refused(fixture.apply(id), "E_GUARD_APPROVAL_EXPIRED");
    assert!(fixture.state()["active"].is_null());
    assert_frozen(fixture.acquire("first", "build", "1"));
}

#[test]
fn a_denied_approval_is_reported_and_audited_once() {
    let fixture = Fixture::new(RAM_FREEZE);
    let id = fixture.request();
    fixture.decide(&id, "deny");
    for _ in 0..2 {
        refused(fixture.apply(&id), "E_GUARD_APPROVAL_DENIED");
    }
    assert!(wait_for(5, || fixture.notes() == 2));
    assert!(fixture.state()["active"].is_null());
    assert_frozen(fixture.acquire("first", "build", "1"));
}

#[test]
fn only_one_override_runs_and_it_survives_a_restart() {
    let fixture = Fixture::new(RAM_FREEZE);
    let first = fixture.request();
    let second = fixture.request();
    for id in [&first, &second] {
        fixture.decide(id, "approve");
    }
    let apply = fixture.apply(&first);
    assert_eq!(apply.code, 0, "{}", apply.all());
    refused(fixture.apply(&second), "E_GUARD_OVERRIDE_ACTIVE");

    let saved = fixture.state();
    fixture.replace_state(&saved);
    let listed = fixture.cli(&["list"]);
    assert_eq!(listed.code, 0, "{}", listed.all());
    assert!(listed
        .stdout
        .contains(&format!("approval={first} expires_at=")));
    assert_eq!(fixture.state(), saved);
    assert_eq!(
        fixture.env.rpc(json!({"type":"approval.show","id":second}))["approval"]["state"],
        "approved"
    );

    let cancelled = fixture.cli(&["cancel"]);
    assert_eq!(cancelled.code, 0, "{}", cancelled.all());
    let apply = fixture.apply(&second);
    assert_eq!(apply.code, 0, "{}", apply.all());
    assert_eq!(fixture.state()["active"]["approval_id"], second);
}

#[test]
fn reads_a_preview_without_creating_an_approval_and_refuses_an_ai_actor() {
    let fixture = Fixture::new("");
    let args = [
        "guard",
        "override",
        "request",
        "--minutes",
        "5",
        "--reason",
        REASON,
    ];
    let preview = fixture.env.cli(&[&["--dry-run"][..], &args].concat());
    assert_eq!(preview.code, 0, "{}", preview.all());
    assert!(preview.stdout.contains("Would request approval"));
    let out = Command::new(&core_bins().cli)
        .args(args)
        .env("HOME", &fixture.env.home)
        .env("OXIDEPM_HOME", &fixture.env.home)
        .env("OXIDEPM_ACTOR", "ai:builder")
        .current_dir(fixture.env.project())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let error = String::from_utf8(out.stderr).unwrap();
    assert!(
        error.contains("ai:builder may not run the verb 'guard'"),
        "{error}"
    );
    assert_eq!(
        fixture.env.rpc(json!({"type":"approval.list"}))["approvals"],
        json!([])
    );
    assert!(!fixture.state_path().exists());
}
