use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use oxidepm_core::{AppSpec, Runtime};
use oxidepm_runtime_testkit::{hex, wait_for, Env};
use oxidepm_time::Timestamp;
use serde_json::{json, Value};

mod support;

const CONFIG: &str = "poll_interval_secs = 60\ndebounce_ms = 0\nrate_limit_secs = 0\n";
const PREFIX: &str = "oxd_canary_";
const REGISTRY: &str = "canaries.json";

struct Service {
    child: Child,
    protocol: BufReader<UnixStream>,
    stderr: tempfile::NamedTempFile,
    request: u64,
}

#[derive(Default)]
struct Reply {
    stdout: String,
    stderr: String,
    code: i64,
    data: Value,
}

impl Service {
    fn start(state: &Path) -> Self {
        let (protocol, child_io) = UnixStream::pair().unwrap();
        protocol
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let stderr = tempfile::NamedTempFile::new().unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_oxidepm-sentinel"))
            .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
            .stdin(OwnedFd::from(child_io.try_clone().unwrap()))
            .stdout(OwnedFd::from(child_io))
            .stderr(stderr.reopen().unwrap())
            .spawn()
            .unwrap();
        let mut service = Self {
            child,
            protocol: BufReader::new(protocol),
            stderr,
            request: 0,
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
        assert_eq!(init.data["protocol"], 1);
        service
    }

    fn send(&mut self, frame: Value) {
        serde_json::to_writer(self.protocol.get_mut(), &frame).unwrap();
        self.protocol.get_mut().write_all(b"\n").unwrap();
    }

    fn call(&mut self, method: &str, params: Value) -> Reply {
        self.request += 1;
        let id = self.request;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut reply = Reply::default();
        loop {
            let mut line = String::new();
            assert_ne!(self.protocol.read_line(&mut line).unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            match frame["method"].as_str() {
                Some("host.request") => {
                    let kind = &frame["params"]["request"]["type"];
                    self.send(json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {"response": {"type": kind, "apps": []}},
                    }));
                }
                Some("invoke.output") => {
                    let params = &frame["params"];
                    assert_eq!(params["id"], id);
                    let output = match params["stream"].as_str().unwrap() {
                        "stdout" => &mut reply.stdout,
                        "stderr" => &mut reply.stderr,
                        _ => panic!("unexpected Sentinel output stream"),
                    };
                    output.push_str(params["text"].as_str().unwrap());
                }
                None if frame["id"] == id => {
                    let result = &frame["result"];
                    assert!(result.is_object(), "missing Sentinel protocol response");
                    reply.code = result["exit_code"].as_i64().unwrap_or_default();
                    reply.data = result.get("result").unwrap_or(result).clone();
                    return reply;
                }
                _ => panic!("unexpected Sentinel frame"),
            }
        }
    }

    fn invoke(&mut self, args: &[&str], dry_run: bool) -> Reply {
        self.invoke_as("human", args, dry_run)
    }

    fn invoke_as(&mut self, actor_class: &str, args: &[&str], dry_run: bool) -> Reply {
        self.call(
            "command.invoke",
            json!({
                "verb": "sentinel", "argv": args, "cwd": "/", "dry_run": dry_run,
                "actor": {"class": actor_class, "label": "operator"}
            }),
        )
    }

    fn run(&mut self, args: &[&str]) -> Value {
        let reply = self.invoke(args, false);
        assert_eq!(reply.code, 0, "{}", reply.stderr);
        reply.data
    }

    fn new_canary(&mut self, name: &str) -> String {
        self.run(&["canary", "new", name])["token"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn logs(&mut self, seq: u64, lines: &[(&str, bool)]) {
        let now = Timestamp::now();
        let lines: Vec<_> = lines
            .iter()
            .enumerate()
            .map(|(offset, (line, untrusted))| {
                json!({
                    "seq": seq + offset as u64, "ts": now, "line": line, "untrusted": untrusted,
                    "stream": "stdout", "level": "unknown"
                })
            })
            .collect();
        self.send(json!({
            "jsonrpc": "2.0", "method": "event", "params": {
                "seq": seq, "at": now, "family": "log", "kind": "lines",
                "app": {"id": 7, "name": "worker"}, "data": {"lines": lines},
            }
        }));
    }

    fn item(&mut self, kind: &str) -> Option<Value> {
        self.run(&["items"])
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["kind"] == kind)
            .cloned()
    }

    fn wait_for_item(&mut self, kind: &str, value: u64) -> Value {
        let mut item = None;
        assert!(
            wait_for(5, || {
                item = self.item(kind);
                item.as_ref().is_some_and(|item| item["value"] == value)
            }),
            "missing {kind} item with value {value}"
        );
        item.unwrap()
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

fn state() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("config.toml"), CONFIG).unwrap();
    dir
}

fn assert_absent(dir: &Path, needles: &[&str]) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            assert_absent(&path, needles);
        } else if kind.is_file() {
            let bytes = fs::read(&path).unwrap();
            for needle in needles {
                assert!(
                    !contains(&bytes, needle),
                    "private text in {}",
                    path.display()
                );
            }
        }
    }
}

fn contains(bytes: &[u8], needle: &str) -> bool {
    bytes
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

fn assert_token_shape(token: &str) {
    let suffix = token.strip_prefix(PREFIX).unwrap();
    assert_eq!(suffix.len(), 32);
    assert!(suffix
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
}

#[test]
fn the_token_is_printed_once_and_only_its_hash_is_stored() {
    let state = state();
    let mut service = Service::start(state.path());
    let reply = service.invoke(&["canary", "new", "deployment"], false);
    assert_eq!(reply.code, 0, "{}", reply.stderr);
    let token = reply.data["token"].as_str().unwrap();
    assert_token_shape(token);
    assert_eq!(reply.stdout.trim(), token);
    assert_eq!(reply.data.to_string().matches(token).count(), 1);
    assert!(reply.stderr.is_empty());
    let registry = state.path().join(REGISTRY);
    let bytes = fs::read(&registry).unwrap();
    assert!(contains(&bytes, &hex(token.as_bytes())));
    assert!(!contains(&bytes, token));
    assert_eq!(
        fs::metadata(&registry).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let list = service.run(&["canary", "list"]);
    assert_eq!(list[0]["name"], "deployment");
    assert!(list[0]["created_at"].as_u64().unwrap() > 0);
    assert_eq!(list[0]["hit_count"], 0);
    assert!(!list.to_string().contains(token));
    assert!(!list.to_string().contains(&hex(token.as_bytes())));
    let duplicate = service.invoke(&["canary", "new", "deployment"], false);
    assert_ne!(duplicate.code, 0);
    assert!(duplicate.stdout.is_empty());
    assert_eq!(fs::read(&registry).unwrap(), bytes);
    assert_absent(state.path(), &[token]);
}

#[test]
fn dry_run_stores_nothing() {
    let state = state();
    let mut service = Service::start(state.path());
    let preview = service.invoke(&["canary", "new", "preview"], true);
    assert_eq!(preview.code, 0, "{}", preview.stderr);
    let placeholder = preview.data["token"].as_str().unwrap();
    assert!(!placeholder.contains(PREFIX));
    assert_eq!(preview.stdout.trim(), placeholder);
    assert!(!state.path().join(REGISTRY).exists());
    assert_eq!(service.run(&["canary", "list"]), json!([]));

    service.new_canary("preview");
    let registry = state.path().join(REGISTRY);
    let before = fs::read(&registry).unwrap();
    assert_eq!(
        service.invoke(&["canary", "remove", "preview"], true).code,
        0
    );
    assert_eq!(fs::read(registry).unwrap(), before);
}

#[test]
fn a_known_canary_in_a_log_line_raises_a_critical_item_without_the_value() {
    let state = state();
    fs::write(
        state.path().join("config.toml"),
        format!(
            "{CONFIG}[[log_rules]]\nname = 'auth'\nregex = '(?i)waiting for authentication'\n\
             apps = ['worker']\nwindow_secs = 60\ncount = 1\naction = 'flag'\n"
        ),
    )
    .unwrap();
    let mut service = Service::start(state.path());
    let token = service.new_canary("deployment");
    let mixed = format!("Waiting for authentication private-message {token} {token}");
    let at_cap = format!("{}{token}", " ".repeat(1024 - token.len()));
    service.logs(1, &[(&mixed, true), (&at_cap, true)]);
    let item = service.wait_for_item("canary:deployment", 2);
    assert_eq!(item["subject"], 7);
    assert_eq!(item["label"], "worker");
    assert_eq!(item["severity"], "critical");
    for (line, id) in item["evidence_ids"].as_array().unwrap().iter().enumerate() {
        assert!(id
            .as_str()
            .unwrap()
            .starts_with(&format!("log:7:{}:", line + 1)));
    }
    assert_eq!(item["evidence_ids"].as_array().unwrap().len(), 2);
    service.logs(3, &[(&token, true)]);
    service.wait_for_item("canary:deployment", 3);
    let items = service.run(&["items"]).to_string();
    let ledger = service.run(&["sent"]);
    assert_eq!(ledger[0]["item"]["kind"], "canary:deployment");
    for value in [&items, &ledger.to_string()] {
        assert!(!value.contains(&token) && !value.contains("private-message"));
    }
    let evidence = fs::read_to_string(state.path().join("log-evidence.jsonl")).unwrap();
    let mut ids = std::collections::BTreeSet::new();
    for line in evidence.lines() {
        let record: Value = serde_json::from_str(line).unwrap();
        assert_eq!(record["snippet"], "[redacted]");
        ids.insert(record["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(ids.len(), 3);
    assert!(state.path().join("feed.json").exists());
    assert!(state
        .path()
        .join("alerts/00000000000000000001.json")
        .exists());
    assert_absent(
        state.path(),
        &[&token, "private-message", "Waiting for authentication"],
    );
    let stderr = fs::read(service.stderr.path()).unwrap();
    assert!(!contains(&stderr, &token));

    drop(service);
    let mut service = Service::start(state.path());
    assert_eq!(service.run(&["canary", "list"])[0]["hit_count"], 3);
}

#[test]
fn an_unknown_canary_shaped_token_is_a_warning_item() {
    let state = state();
    let mut service = Service::start(state.path());
    let token = format!("{PREFIX}{}", "abcdef01".repeat(4));
    service.logs(1, &[(&token, true)]);
    let item = service.wait_for_item("canary_unknown", 1);
    assert_eq!(item["severity"], "warning");
    assert_eq!(item["label"], "worker");
    assert!(!item.to_string().contains(&token));
    assert_absent(state.path(), &[&token]);
}

#[test]
fn a_removed_canary_becomes_unknown_not_silent() {
    let state = state();
    let mut service = Service::start(state.path());
    let token = service.new_canary("retired");
    service.run(&["canary", "remove", "retired"]);
    assert_eq!(service.run(&["canary", "list"]), json!([]));
    service.logs(1, &[(&token, true)]);
    assert_eq!(
        service.wait_for_item("canary_unknown", 1)["severity"],
        "warning"
    );
    assert!(service.item("canary:retired").is_none());
}

#[test]
fn the_registry_limit_is_32() {
    let state = state();
    let mut service = Service::start(state.path());
    for i in 0..32 {
        service.new_canary(&format!("name-{i}"));
    }
    let path = state.path().join(REGISTRY);
    let before = fs::read(&path).unwrap();
    let extra = service.invoke(&["canary", "new", "extra"], false);
    assert_ne!(extra.code, 0);
    assert!(extra.stderr.contains("32"));
    assert!(extra.stdout.is_empty());
    assert_eq!(fs::read(&path).unwrap(), before);
    service.run(&["canary", "remove", "name-0"]);
    assert_token_shape(&service.new_canary("extra"));
    assert_eq!(
        service.run(&["canary", "list"]).as_array().unwrap().len(),
        32
    );
}

#[test]
fn canary_commands_reject_invalid_names_and_extra_arguments() {
    let state = state();
    let mut service = Service::start(state.path());
    for args in [
        &["canary", "new", "UPPER"][..],
        &["canary", "new", "contains_underscore"],
        &["canary", "new", &"a".repeat(33)],
        &["canary", "new", ""],
        &["canary", "new", "valid", "extra"],
        &["canary", "remove", "valid", "extra"],
        &["canary", "list", "extra"],
    ] {
        assert_eq!(service.invoke(args, false).code, 2, "{args:?}");
    }
    assert!(!state.path().join(REGISTRY).exists());
    let valid = "a".repeat(32);
    assert_token_shape(&service.new_canary(&valid));
}

#[test]
fn fuzz_inputs_with_controls_ansi_and_very_long_lines_never_reach_items() {
    let state = state();
    let mut service = Service::start(state.path());
    let token = service.new_canary("deployment");
    let mut rng = 17u32;
    let lines: Vec<String> = (0..12)
        .map(|_| {
            let mut input = "terminal-fragment\u{1b}[31m\u{0000}\u{2028}".to_owned();
            for _ in 0..600 {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                input.push(char::from((rng >> 24) as u8));
            }
            input.push_str(&"界".repeat(400));
            input.push_str(&token);
            input
        })
        .collect();
    let mut batch: Vec<_> = lines.iter().map(|line| (line.as_str(), true)).collect();
    let split = format!("{PREFIX}{}\u{1b}[31m{}", "a".repeat(16), "b".repeat(16));
    let over_cap = format!("{}{token}", " ".repeat(1025 - token.len()));
    batch.extend(
        [(&split, true), (&over_cap, true), (&token, false)].map(|(line, ok)| (line.as_str(), ok)),
    );
    for (offset, lines) in batch.chunks(4).enumerate() {
        service.logs(1 + 4 * offset as u64, lines);
    }
    // A later item is a barrier on the same log queue.
    let barrier = format!("{PREFIX}{}", "e".repeat(32));
    service.logs(16, &[(&barrier, true)]);
    service.wait_for_item("canary_unknown", 1);
    assert!(service.item("canary:deployment").is_none());

    let with_controls = format!("terminal-fragment\u{1b}[31m{token}\u{0000}\u{2028}");
    service.logs(17, &[(&with_controls, true)]);
    service.wait_for_item("canary:deployment", 1);
    assert_absent(state.path(), &[&token, "terminal-fragment", "[31m"]);
}

fn start_app(env: &Env, name: &str, token: &str, log_stream: bool) -> u64 {
    let input = env.project().join(name);
    fs::write(&input, format!("fixture-private {token}\n")).unwrap();
    let mut spec = AppSpec::new(name.into(), Runtime::CMD, "/bin/sh".into(), env.project());
    spec.args = vec![
        "-c".into(),
        "cat \"$1\"; exec sleep 60".into(),
        "fixture".into(),
        input.to_str().unwrap().into(),
    ];
    spec.adapters
        .insert("sentinel".into(), json!({"log_stream": log_stream}));
    let started = env.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(started["type"], "started", "{started}");
    env.wait_running(name);
    assert!(wait_for(5, || env.app_log(name, "out").contains(token)));
    env.app(name).unwrap()["state"]["app_id"].as_u64().unwrap()
}

#[test]
fn a_canary_in_an_app_that_did_not_opt_in_is_never_seen() {
    let (env, fingerprint) = support::install(CONFIG);
    if !support::enable(&env, &fingerprint, &[]) {
        return;
    }
    let token = support::result(&env, &["canary", "new", "fixture"]).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    start_app(&env, "private-worker", &token, false);
    let subscribed = start_app(&env, "public-worker", &token, true);
    assert!(wait_for(10, || support::result(&env, &["items"])
        .is_some_and(|items| {
            items
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == "canary:fixture")
        })));
    let json = env.cli_raw(&["--json", "sentinel", "items"]);
    assert_eq!(json.code, 0);
    assert!(!json.stdout.contains(&token) && !json.stderr.contains(&token));
    let items: Value = serde_json::from_str(&json.stdout).unwrap();
    let hits: Vec<_> = items["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "canary:fixture")
        .collect();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["subject"], subscribed);
    assert_eq!(hits[0]["label"], "public-worker");
    assert_eq!(hits[0]["severity"], "critical");
    assert_eq!(
        support::result(&env, &["canary", "list"]).unwrap()[0]["hit_count"],
        1
    );
    let state = env.adapter_state_dir("sentinel");
    for output in [
        "items.json",
        "sent.jsonl",
        "log-evidence.jsonl",
        "feed.json",
        "alerts",
    ] {
        assert!(state.join(output).exists());
    }
    assert_absent(&state, &[&token, "fixture-private"]);
    assert!(!env.daemon_stderr().contains(&token));

    let human = env.cli_raw(&["sentinel", "canary", "new", "human-output"]);
    assert_eq!(human.code, 0, "{}", human.stderr);
    assert_token_shape(human.stdout.trim());
    assert_eq!(human.stdout.lines().count(), 1);
    let json = env.cli_raw(&["--json", "sentinel", "canary", "new", "json-output"]);
    assert_eq!(json.code, 0, "{}", json.stderr);
    let response: Value = serde_json::from_str(&json.stdout).unwrap();
    let json_token = response["result"]["token"].as_str().unwrap();
    assert_token_shape(json_token);
    assert_eq!(json.stdout.matches(json_token).count(), 1);
    assert_absent(&state, &[human.stdout.trim(), json_token]);
}

#[test]
fn non_human_actors_cannot_mutate_feedback_or_canaries_but_can_attach() {
    let dir = tempfile::tempdir().unwrap();
    let mut service = Service::start(dir.path());
    service.new_canary("ops");
    for class in ["ai", "system", "adapter", ""] {
        for dry_run in [false, true] {
            for args in [
                &["canary", "new", "other"][..],
                &["canary", "remove", "ops"],
                &["resolve", "crash_loop:1"],
                &["wrong", "crash_loop:1"],
            ] {
                let reply = service.invoke_as(class, args, dry_run);
                assert_eq!(reply.code, 1, "{class} {args:?} dry_run={dry_run}");
                assert!(
                    reply.stderr.contains("only a human actor"),
                    "{class} {args:?}: {}",
                    reply.stderr
                );
            }
        }
    }
    let list = service.invoke_as("system", &["canary", "list"], false);
    assert_eq!(list.code, 0, "{}", list.stderr);
    let attach = service.invoke_as("system", &["attach", "missing:1", "{}"], false);
    assert!(
        attach.stderr.contains("No item with ID"),
        "expected system attach to pass actor check: {}",
        attach.stderr
    );
}
