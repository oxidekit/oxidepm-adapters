use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::rules::keyring;
use oxidepm_runtime_testkit::{core_bins, wait_for, Env};
use oxidepm_time::Timestamp;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::UnixListener;
use tokio::sync::watch;

#[allow(dead_code)]
mod support;

#[path = "support/fake_bus.rs"]
mod fake_bus;

const CONFIG: &str = "poll_interval_secs = 1\ndebounce_ms = 0\nrate_limit_secs = 0\n[rules.keyring]\nenabled = true\ninterval_secs = 10\n";
const HOOK_CONFIG: &str = "[rules.keyring.unlock_hook]\nname = 'desktop'\n";
const APPROVAL: &str = "apr_0123456789abcdef0123456789abcdef";
const FOREIGN: &str = "apr_0123456789abcdef0123456789abcde0";
const KIND: &str = "sentinel.keyring-unlock";
const READY: &str = "hooks/ready/desktop.json";
const CONSUMED_AT: &str = "2026-12-02T00:00:00.123Z";

struct Fixture {
    dir: tempfile::TempDir,
    bus: PathBuf,
    bus_state: Option<watch::Sender<fake_bus::State>>,
    task: Option<tokio::task::JoinHandle<io::Result<()>>>,
}

impl Fixture {
    fn new(state: Option<fake_bus::State>, config: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bus = dir.path().join("bus");
        let (bus_state, task) = state
            .map(|state| {
                let listener = UnixListener::bind(&bus).unwrap();
                let (state, receiver) = watch::channel(state);
                (
                    Some(state),
                    Some(tokio::spawn(fake_bus::serve(listener, receiver))),
                )
            })
            .unwrap_or_default();
        fs::write(dir.path().join("config.toml"), config).unwrap();
        Self {
            dir,
            bus,
            bus_state,
            task,
        }
    }

    fn start(&self) -> Service {
        Service::start(self.dir.path(), &self.bus)
    }

    fn ready(&self) -> PathBuf {
        self.dir.path().join(READY)
    }

    fn set_locked(&self, locked: bool) {
        self.bus_state
            .as_ref()
            .unwrap()
            .send_replace(present(locked));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct Service {
    child: Child,
    io: BufReader<UnixStream>,
    call_id: u64,
    requests: Vec<Value>,
    consume_allowed: bool,
}

impl Service {
    fn start(state: &Path, bus: &Path) -> Self {
        let (io, child_io) = UnixStream::pair().unwrap();
        io.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_oxidepm-sentinel"))
            .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
            .env(keyring::BUS_ENV, bus)
            .stdin(OwnedFd::from(child_io.try_clone().unwrap()))
            .stdout(OwnedFd::from(child_io))
            .spawn()
            .unwrap();
        let mut service = Self {
            child,
            io: BufReader::new(io),
            call_id: 0,
            requests: Vec::new(),
            consume_allowed: true,
        };
        let version = env!("CARGO_PKG_VERSION");
        let init = service.call(
            "initialize",
            json!({
                "protocols": [1],
                "host": {"name": "oxidepmd", "version": version},
                "adapter": {"name": "sentinel", "version": version},
                "kind": "service",
                "grant": {"level": "lifecycle", "scope": "opted-in"},
                "paths": {"state": state},
                "limits": {"max_line": 262144, "max_in_flight": 32, "event_queue": 1024}
            }),
        );
        assert_eq!(init["protocol"], 1);
        service
    }

    fn send(&mut self, frame: Value) {
        serde_json::to_writer(self.io.get_mut(), &frame).unwrap();
        self.io.get_mut().write_all(b"\n").unwrap();
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.call_id += 1;
        let id = self.call_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert_ne!(self.io.read_line(&mut line).unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            match frame["method"].as_str() {
                Some("host.request") => self.answer_host(frame),
                Some("invoke.output") => {}
                None if frame["id"] == id => {
                    assert!(frame["result"].is_object(), "{frame}");
                    return frame["result"].clone();
                }
                _ => panic!("unexpected protocol frame: {frame}"),
            }
        }
    }

    fn answer_host(&mut self, frame: Value) {
        let request = &frame["params"]["request"];
        let response = match request["type"].as_str().unwrap() {
            "status" | "status_snapshot" => json!({"type": request["type"], "apps": []}),
            "approval.request" => {
                self.requests.push(request.clone());
                row("pending")
            }
            "approval.consume" => {
                self.requests.push(request.clone());
                if self.consume_allowed {
                    self.consume_allowed = false;
                    row("consumed")
                } else {
                    json!({"type": "error", "code": "E_APPROVAL_CONFLICT"})
                }
            }
            kind => panic!("unexpected host request: {kind}"),
        };
        self.send(json!({
            "jsonrpc": "2.0", "id": frame["id"], "result": {"response": response}
        }));
    }

    fn invoke(&mut self, args: &[&str]) -> Value {
        let result = self.call(
            "command.invoke",
            json!({
                "verb": "sentinel", "argv": args, "cwd": "/", "dry_run": false,
                "actor": {"class": "human", "label": "operator"}
            }),
        );
        assert_eq!(result["exit_code"], 0, "{result}");
        result["result"].clone()
    }

    fn item(&mut self, kind: &str) -> Option<Value> {
        self.invoke(&["items"])
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["kind"] == kind)
            .cloned()
    }

    fn await_state(&mut self, state: &str) -> Value {
        let mut reading = Value::Null;
        assert!(
            wait_for(20, || {
                reading = self.invoke(&["status"])["keyring"].clone();
                reading["value"] == state
            }),
            "expected {state}, got {reading}"
        );
        reading
    }

    fn await_detail(&mut self, status: &str) {
        let mut item = None;
        assert!(
            wait_for(5, || {
                item = self.item("keyring");
                item.as_ref()
                    .and_then(|item| item["detail"].as_str())
                    .is_some_and(|detail| detail.contains(status) && detail.contains(APPROVAL))
            }),
            "expected {status}, got {item:?}"
        );
    }

    fn event(&mut self, seq: u64, family: &str, kind: &str, app: Value, data: Value) {
        self.send(json!({
            "jsonrpc": "2.0", "method": "event", "params": {
                "seq": seq, "at": Timestamp::now(), "family": family, "kind": kind,
                "app": app, "data": data
            }
        }));
    }

    fn decision(&mut self, seq: u64, id: &str, state: &str) {
        self.event(
            seq,
            "approval",
            state,
            Value::Null,
            json!({
                "id": id, "kind": KIND, "requester": "adapter:sentinel", "state": state,
                "expires_at": Timestamp::now()
            }),
        );
    }

    fn request_count(&self) -> usize {
        self.requests
            .iter()
            .filter(|request| request["type"] == "approval.request")
            .count()
    }

    fn consume_count(&self) -> usize {
        self.requests.len() - self.request_count()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn row(state: &str) -> Value {
    json!({"type": "approval", "approval": {
        "id": APPROVAL, "requester": "adapter:sentinel", "requester_via": "adapter",
        "kind": KIND, "subject": "desktop", "subject_sha256": digest(),
        "state": state, "consumed_at": (state == "consumed").then_some(CONSUMED_AT)
    }})
}

fn present(locked: bool) -> fake_bus::State {
    fake_bus::State {
        running: true,
        has_default_collection: true,
        locked,
    }
}

fn digest() -> String {
    format!("{:x}", Sha256::digest(b"sentinel.keyring-unlock\ndesktop"))
}

fn expected_request(ttl_secs: u32) -> Value {
    json!({
        "type": "approval.request",
        "kind": KIND,
        "subject": "desktop",
        "subject_sha256": digest(),
        "purpose": "Run the keyring unlock helper named desktop. The helper asks you for the password; Sentinel never sees it.",
        "ttl_secs": ttl_secs
    })
}

fn configured() -> String {
    format!("{CONFIG}{HOOK_CONFIG}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_with_a_hook_requests_one_approval() {
    let fixture = Fixture::new(Some(present(true)), &configured());
    let mut service = fixture.start();
    let first = service.await_state("locked")["evidence_ids"].clone();
    service.await_detail("approval requested");
    assert!(wait_for(20, || service.invoke(&["status"])["keyring"]
        ["evidence_ids"]
        != first));
    assert_eq!(service.requests, [expected_request(600)]);
    service.await_detail("approval requested");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hook_configured_requests_nothing() {
    let fixture = Fixture::new(Some(present(true)), CONFIG);
    let mut service = fixture.start();
    service.await_state("locked");
    assert!(service.requests.is_empty());
    assert!(!fixture.ready().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absent_and_unknown_never_request() {
    let absent = fake_bus::State {
        running: false,
        ..present(false)
    };
    for (expected, state) in [("absent", Some(absent)), ("unknown", None)] {
        let fixture = Fixture::new(state, &configured());
        let mut service = fixture.start();
        service.await_state(expected);
        assert!(service.requests.is_empty());
        assert!(!fixture.ready().exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_does_not_request_again_inside_30_minutes() {
    let fixture = Fixture::new(Some(present(true)), &configured());
    {
        let mut service = fixture.start();
        service.await_state("locked");
        assert_eq!(service.requests, [expected_request(600)]);
    }
    let mut service = fixture.start();
    service.await_state("locked");
    service.decision(1, APPROVAL, "approved");
    assert_eq!(service.item("keyring").unwrap()["value"], 1);
    assert!(service.requests.is_empty());
    assert!(!fixture.ready().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approved_event_consumes_and_writes_the_ready_file_with_only_four_fields() {
    let fixture = Fixture::new(Some(present(true)), &configured());
    let mut service = fixture.start();
    service.await_state("locked");
    service.decision(1, APPROVAL, "approved");
    service.await_detail("approval consumed");
    assert_eq!(
        service.requests[1],
        json!({
            "type": "approval.consume", "id": APPROVAL, "kind": KIND, "subject": "desktop",
            "subject_sha256": digest()
        })
    );
    let file = fixture.ready();
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    for dir in [
        file.parent().unwrap(),
        file.parent().unwrap().parent().unwrap(),
    ] {
        assert_eq!(
            fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let raw = fs::read(file).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).unwrap(),
        json!({
            "schema": 1, "hook": "desktop", "approval": APPROVAL, "consumed_at": 1796169600123_u64
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denied_expired_and_cancelled_write_no_file() {
    for state in ["denied", "expired", "cancelled"] {
        let fixture = Fixture::new(Some(present(true)), &configured());
        let mut service = fixture.start();
        service.await_state("locked");
        service.decision(1, APPROVAL, state);
        service.await_detail(state);
        assert!(!fixture.ready().exists());
        assert_eq!(service.consume_count(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_consume_is_refused_and_writes_nothing() {
    let fixture = Fixture::new(Some(present(true)), &configured());
    let mut service = fixture.start();
    service.await_state("locked");
    service.consume_allowed = false;
    service.decision(1, APPROVAL, "approved");
    service.await_detail("approval consume refused");
    service.decision(2, APPROVAL, "approved");
    assert!(service.item("keyring").is_some());
    assert_eq!(service.consume_count(), 1);
    assert!(!fixture.ready().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_for_a_foreign_id_is_ignored() {
    let fixture = Fixture::new(Some(present(true)), &configured());
    let mut service = fixture.start();
    service.await_state("locked");
    service.decision(1, FOREIGN, "approved");
    service.decision(2, APPROVAL, "denied");
    service.await_detail("approval denied");
    assert_eq!(service.consume_count(), 0);
    assert!(!fixture.ready().exists());
}

#[test]
fn command_key_in_config_is_rejected() {
    assert!(Config::parse(&configured()).is_ok());
    assert!(Config::parse(&format!("{}command = 'anything'\n", configured())).is_err());
    for (name, ttl, accepted) in [
        ("a-b0", 60, true),
        ("a", 3600, true),
        ("", 600, false),
        ("../desktop", 600, false),
        ("Desktop", 600, false),
        ("abcdefghijklmnopqrstuvwxyz1234567", 600, false),
        ("a", 59, false),
        ("a", 3601, false),
    ] {
        let text =
            format!("{CONFIG}[rules.keyring.unlock_hook]\nname = '{name}'\nttl_secs = {ttl}");
        assert_eq!(Config::parse(&text).is_ok(), accepted, "{text}");
    }
    assert!(Config::parse(&format!(
        "{CONFIG}[rules.keyring.unlock_hook]\nttl_secs = 60"
    ))
    .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ready_file_and_request_never_contain_log_or_alert_text() {
    let config = format!(
        "{}ttl_secs = 120\n[log_pack.keyring_prompt]\nenabled = true\napps = ['worker']\n",
        configured()
    );
    let fixture = Fixture::new(Some(present(false)), &config);
    let mut service = fixture.start();
    service.await_state("unlocked");
    let log = "Failed to unlock: unrelated local text";
    service.event(
        1,
        "log",
        "lines",
        json!({"id": 7, "name": "worker"}),
        json!({
            "lines": [{"seq": 1, "ts": Timestamp::now(), "line": log, "stream": "stderr",
                       "level": "unknown", "untrusted": true}]
        }),
    );
    assert!(wait_for(5, || service
        .item("log_pattern:keyring-prompt")
        .is_some()));
    fixture.set_locked(true);
    service.await_state("locked");
    assert_eq!(service.requests, [expected_request(120)]);
    service.decision(1, APPROVAL, "approved");
    service.await_detail("approval consumed");
    let raw = fs::read_to_string(fixture.ready()).unwrap();
    assert!(!raw.contains(log));
    assert!(!raw.contains("Keyring prompt"));
    assert!(!raw.contains("worker"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_consumes_a_terminal_approval_and_signals_once() {
    let fixture = Fixture::new(Some(present(true)), &configured());
    let bus = fixture.bus.to_str().unwrap();
    let address = format!("unix:path={bus}");
    let env = Env::bare(&[
        ("DBUS_SESSION_BUS_ADDRESS", &address),
        (keyring::BUS_ENV, bus),
    ]);
    let fingerprint = support::import(&env, &configured());
    if !support::enable(&env, &fingerprint, &[]) {
        return;
    }
    let approvals = env.cli_raw(&["--json", "approvals", "list"]);
    assert_eq!(approvals.code, 0, "{}", approvals.all());
    let approvals: Value = serde_json::from_str(&approvals.stdout).unwrap();
    let rows = approvals.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["state"], "pending");
    assert_eq!(rows[0]["kind"], KIND);
    assert_eq!(rows[0]["requester"], "adapter:sentinel");
    let id = rows[0]["id"].as_str().unwrap();
    assert!(id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'));

    let approve = || {
        let mut terminal = Command::new("script")
            .args([
                "-qec",
                &format!("oxidepm approvals approve {id}"),
                "/dev/null",
            ])
            .env("HOME", &env.home)
            .env("OXIDEPM_HOME", &env.home)
            .env(
                "PATH",
                std::env::join_paths(
                    std::iter::once(core_bins().cli.parent().unwrap().to_path_buf())
                        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                )
                .unwrap(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        terminal
            .stdin
            .take()
            .unwrap()
            .write_all(b"approve\n")
            .unwrap();
        terminal.wait_with_output().unwrap()
    };
    let output = approve();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );

    let ready = env.adapter_state_dir("sentinel").join(READY);
    assert!(wait_for(10, || ready.is_file()), "{}", env.daemon_stderr());
    let opened = fs::File::open(&ready).unwrap();
    let file: Value = serde_json::from_reader(&opened).unwrap();
    assert_eq!(file["approval"], id);
    let show = env.cli_raw(&["--json", "approvals", "show", id]);
    assert_eq!(show.code, 0, "{}", show.all());
    assert_eq!(
        serde_json::from_str::<Value>(&show.stdout).unwrap()["state"],
        "consumed"
    );
    let directory = ready.parent().unwrap();
    assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    let replay = approve();
    assert!(!replay.status.success());
    assert!(String::from_utf8_lossy(&replay.stdout).contains("consumed"));
    assert_eq!(
        fs::metadata(&ready).unwrap().ino(),
        opened.metadata().unwrap().ino()
    );
    assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&ready).unwrap()).unwrap(),
        file
    );
}
