mod common;
#[path = "common/service.rs"]
mod service;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use oxidepm_adapter_ledger::{Change, RowState, Store};
use serde_json::{json, Value};
use tempfile::TempDir;

const FILE_SPEC: &str =
    r#"{"kind":"file","file":"build.json","done":"/done","total":"/total","max_age_secs":600}"#;

struct Fixture {
    child: Child,
    socket: BufReader<UnixStream>,
    dir: TempDir,
    next_id: u64,
    notes: Vec<String>,
    stdout: String,
    requests: Vec<Value>,
    status_reply: Option<Value>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let (socket, peer) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_oxidepm-ledger"))
            .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
            .stdin(Stdio::from(OwnedFd::from(peer.try_clone().unwrap())))
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .spawn()
            .unwrap();
        let mut fixture = Self {
            child,
            socket: BufReader::new(socket),
            dir,
            next_id: 2,
            notes: Vec::new(),
            stdout: String::new(),
            requests: Vec::new(),
            status_reply: Some(json!({"type": "status_snapshot", "apps": []})),
        };
        let init = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocols": [1], "kind": "service",
                "host": {"name": "oxidepmd", "version": "0.5.0"},
                "adapter": {"name": "ledger", "version": "0.5.0"},
                "grant": {"level": "read", "scope": "opted-in"},
                "paths": {"state": fixture.dir.path()},
                "limits": {"max_line": 262144, "max_in_flight": 32, "event_queue": 1024}
            }
        });
        fixture.send(init);
        assert_eq!(fixture.receive()["result"]["protocol"], 1);
        fixture
    }

    fn state(&self) -> &Path {
        self.dir.path()
    }

    fn store(&self) -> Store {
        Store::open(self.state(), "release").unwrap()
    }

    fn row(&self, id: &str, feeder: &str) {
        let mut row = common::row(id, 2, 0, RowState::Open);
        row.feeder = Some(feeder.into());
        self.store().change(Change::Add(row), false).unwrap();
    }

    fn send(&mut self, frame: Value) {
        writeln!(self.socket.get_mut(), "{frame}").unwrap();
    }

    fn receive(&mut self) -> Value {
        let mut line = String::new();
        self.socket
            .read_line(&mut line)
            .expect("read adapter frame");
        serde_json::from_str(&line).expect("adapter sent a JSON frame")
    }

    fn invoke_as(&mut self, class: &str, dry_run: bool, argv: &[&str]) -> Value {
        self.stdout.clear();
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "command.invoke",
            "params": {"verb": "ledger", "argv": argv, "cwd": self.dir.path(),
                "actor": {"class": class, "label": "operator"}, "dry_run": dry_run}
        }));
        loop {
            let frame = self.receive();
            match frame["method"].as_str() {
                Some("host.audit_note") => {
                    self.notes
                        .push(frame["params"]["text"].as_str().unwrap().into());
                    self.send(json!({"jsonrpc": "2.0", "id": frame["id"], "result": {}}));
                }
                Some("host.request") => {
                    self.requests.push(frame["params"]["request"].clone());
                    if let Some(response) = &self.status_reply {
                        self.send(json!({
                            "jsonrpc": "2.0", "id": frame["id"], "result": {"response": response}
                        }));
                    }
                }
                Some("invoke.output") => {
                    if frame["params"]["stream"] == "stdout" {
                        self.stdout
                            .push_str(frame["params"]["text"].as_str().unwrap());
                    }
                }
                _ => {
                    assert_eq!(frame["id"], id, "{frame}");
                    return frame["result"].clone();
                }
            }
        }
    }

    fn invoke(&mut self, argv: &[&str]) -> Value {
        let answer = self.invoke_as("human", false, argv);
        assert_eq!(answer["exit_code"], 0, "{answer}");
        answer["result"].clone()
    }

    fn definitions(&self) -> PathBuf {
        self.state().join("ledgers/release/feeders.json")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        self.child.wait().unwrap();
    }
}

#[test]
fn sets_lists_and_removes_feeders_without_changing_history() {
    let mut fixture = Fixture::new();
    fixture.row("build", "progress");
    let before = fixture.store().read().unwrap().snapshot;
    fixture.invoke(&["feeder", "set", "release", "progress", FILE_SPEC]);
    let listed = fixture.invoke(&["feeder", "list", "release"]);
    assert_eq!(
        listed["feeders"]["progress"],
        serde_json::from_str::<Value>(FILE_SPEC).unwrap()
    );
    assert_eq!(
        fs::metadata(fixture.definitions())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    fixture.invoke(&["feeder", "remove", "release", "progress"]);
    assert_eq!(
        fixture.invoke(&["feeder", "list", "release"])["feeders"],
        json!({})
    );
    assert_eq!(fixture.store().read().unwrap().snapshot, before);
    assert_eq!(fixture.notes.len(), 2);
    for note in &fixture.notes {
        for value in [
            "release",
            "progress",
            "build.json",
            "/done",
            "/total",
            "600",
        ] {
            assert!(!note.contains(value), "{note}");
        }
    }
}

#[test]
fn refuses_feeder_changes_from_non_human_actors() {
    let mut fixture = Fixture::new();
    fixture.row("build", "progress");
    for class in ["ai", "adapter"] {
        for argv in [
            &["feeder", "set", "release", "progress", FILE_SPEC][..],
            &["feeder", "remove", "release", "progress"][..],
        ] {
            let answer = fixture.invoke_as(class, false, argv);
            assert_eq!(answer["exit_code"], 1, "{answer}");
            assert!(answer["result"]["error"]
                .as_str()
                .unwrap()
                .contains("human"));
        }
    }
    assert!(!fixture.definitions().exists());
    assert!(fixture.notes.is_empty());
}

#[test]
fn refuses_invalid_feeder_file_names() {
    let mut fixture = Fixture::new();
    fixture.row("build", "progress");
    for name in ["sub/build.json", "..", ".build.json"] {
        let mut spec: Value = serde_json::from_str(FILE_SPEC).unwrap();
        spec["file"] = json!(name);
        let input = spec.to_string();
        let answer = fixture.invoke_as(
            "human",
            false,
            &["feeder", "set", "release", "progress", &input],
        );
        assert_eq!(answer["exit_code"], 2, "{answer}");
        assert!(answer["result"]["error"]
            .as_str()
            .unwrap()
            .contains("file name"));
    }
    assert!(!fixture.definitions().exists());
}

#[test]
fn limits_feeder_definitions_and_previews_changes() {
    let mut fixture = Fixture::new();
    fixture.row("build", "progress");
    let argv = ["feeder", "set", "release", "progress", FILE_SPEC];
    let preview = fixture.invoke_as("human", true, &argv);
    assert_eq!(preview["exit_code"], 0, "{preview}");
    assert!(!fixture.definitions().exists());
    assert!(fixture.notes.is_empty());
    for n in 0..32 {
        fixture.invoke(&["feeder", "set", "release", &format!("feed-{n}"), FILE_SPEC]);
    }
    let answer = fixture.invoke_as("human", false, &argv);
    assert_eq!(answer["exit_code"], 2, "{answer}");
    assert!(answer["result"]["error"].as_str().unwrap().contains("32"));
    fixture.invoke(&["feeder", "set", "release", "feed-0", FILE_SPEC]);
    let listed = fixture.invoke(&["feeder", "list", "release"]);
    assert_eq!(listed["feeders"].as_object().unwrap().len(), 32);
}

fn write_feed(state: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    use std::fs::{DirBuilder, OpenOptions};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let dir = state.join("feeds");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let staged = dir.join(".staged");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)
        .unwrap();
    file.write_all(bytes).unwrap();
    let path = dir.join(name);
    fs::rename(&staged, &path).unwrap();
    path
}

fn file_fixture() -> Fixture {
    let mut fixture = Fixture::new();
    fixture.row("build", "progress");
    fixture.invoke(&["feeder", "set", "release", "progress", FILE_SPEC]);
    fixture
}

fn assert_stale(show: &Value, reason: &str) {
    let live = &show["rows"][0]["live"];
    assert_eq!(live["stale"], true, "{show}");
    assert_eq!(live["reason"], reason);
    assert_eq!(live["done"], Value::Null);
    assert_eq!(live["total"], Value::Null);
    assert!(live["at"].is_u64());
}

#[test]
fn displays_updated_file_counts_without_moving_the_row() {
    let mut fixture = file_fixture();
    let before = fixture.store().read().unwrap().snapshot;
    let original = fixture.invoke(&["show", "release"]);
    assert_stale(&original, "missing");
    for done in [1, 3] {
        write_feed(
            fixture.state(),
            "build.json",
            json!({"done": done, "total": 5}).to_string().as_bytes(),
        );
        let show = fixture.invoke(&["show", "release"]);
        assert_eq!(show["rows"][0]["live"]["done"], done);
        assert_eq!(show["rows"][0]["live"]["total"], 5);
        assert_eq!(show["rows"][0]["live"]["stale"], false);
        assert_eq!(show["rows"][0]["live"]["reason"], Value::Null);
        assert!(show["rows"][0]["live"]["at"].is_u64());
        assert!(
            fixture.stdout.contains(&format!("live {done}/5")),
            "{}",
            fixture.stdout
        );
        for key in ["steps", "state"] {
            assert_eq!(show["rows"][0][key], original["rows"][0][key]);
        }
        assert_eq!(show["percent"], original["percent"]);
        let after = fixture.store().read().unwrap().snapshot;
        assert_eq!(after.history_sha256, before.history_sha256);
        assert_eq!(after, before);
    }
}

#[test]
fn reports_invalid_feed_contents_as_stale() {
    let mut fixture = file_fixture();
    let too_large = format!(
        r#"{{"done":0,"total":1,"padding":"{}"}}"#,
        "x".repeat(100 * 1024)
    );
    let too_deep = format!(
        r#"{{"done":0,"total":1,"padding":{}0{}}}"#,
        "[".repeat(150),
        "]".repeat(150)
    );
    for data in [
        r#"{"done":2,"total":1}"#,
        r#"{"done":"1","total":"2"}"#,
        r#"{"done":2,"total":1000000001}"#,
        r#"{"done":2,"total":18446744073709551616}"#,
        r#"{"nested":{"done":1,"total":2}}"#,
        &too_deep,
        &too_large,
    ] {
        write_feed(fixture.state(), "build.json", data.as_bytes());
        assert_stale(&fixture.invoke(&["show", "release"]), "bad_shape");
        assert!(
            fixture.stdout.contains("live stale (bad_shape)"),
            "{}",
            fixture.stdout
        );
    }
}

#[test]
fn refuses_a_symlink_and_a_group_readable_feed() {
    let mut fixture = file_fixture();
    let target = write_feed(fixture.state(), "target.json", br#"{"done":1,"total":2}"#);
    let link = target.with_file_name("build.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_stale(&fixture.invoke(&["show", "release"]), "unreadable");

    let path = write_feed(fixture.state(), "build.json", br#"{"done":1,"total":2}"#);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    assert_stale(&fixture.invoke(&["show", "release"]), "unreadable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o400)).unwrap();
    assert_eq!(
        fixture.invoke(&["show", "release"])["rows"][0]["live"]["done"],
        1
    );
}

#[test]
fn reports_an_unknown_feeder_as_stale() {
    let mut fixture = Fixture::new();
    fixture.row("build", "unknown");
    assert_stale(&fixture.invoke(&["show", "release"]), "unknown_feeder");
}

#[test]
fn refreshes_at_most_sixteen_distinct_feeders_per_page() {
    let mut fixture = Fixture::new();
    write_feed(fixture.state(), "build.json", br#"{"done":1,"total":2}"#);
    for n in 0..17 {
        let id = format!("work-{n:02}");
        fixture.row(&id, &id);
        fixture.invoke(&["feeder", "set", "release", &id, FILE_SPEC]);
    }
    fixture.row("work-17", "work-00");
    let show = fixture.invoke(&["show", "release"]);
    let rows = show["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 18);
    assert!(rows[..16].iter().all(|row| row["live"]["done"] == 1));
    assert_eq!(rows[16]["live"], Value::Null);
    assert_eq!(rows[17]["live"]["done"], 1);

    let next = fixture.invoke(&["show", "release", "--after", "work-15"]);
    assert_eq!(next["rows"][0]["id"], "work-16");
    assert_eq!(next["rows"][0]["live"]["done"], 1);
}

const STATUS_SPEC: &str =
    r#"{"kind":"status","apps":["worker-1","worker-2"],"count":"running","max_age_secs":120}"#;

#[test]
fn shares_one_status_snapshot_and_counts_exact_running_names() {
    let mut fixture = Fixture::new();
    for (row, id) in [("build", "workers"), ("check", "other-workers")] {
        fixture.row(row, id);
        fixture.invoke(&["feeder", "set", "release", id, STATUS_SPEC]);
    }
    fixture.status_reply = Some(json!({
        "type": "status_snapshot", "apps": [
            {"name": "worker-1", "state": "running"},
            {"name": "worker-2", "state": "stopped"},
            {"name": "worker-20", "state": "running"},
            {"name": "Worker-2", "state": "running"}
        ]
    }));
    let show = fixture.invoke(&["show", "release"]);
    for row in show["rows"].as_array().unwrap() {
        assert_eq!(row["live"]["done"], 1, "{show}");
        assert_eq!(row["live"]["total"], 2);
        assert_eq!(row["live"]["stale"], false);
        assert_eq!(row["live"]["reason"], Value::Null);
    }
    assert_eq!(fixture.requests, vec![json!({"type": "status_snapshot"})]);

    fixture.status_reply = Some(json!({
        "type": "status_snapshot", "apps": [{"name": "worker-1", "state": "running"}]
    }));
    let show = fixture.invoke(&["show", "release"]);
    for row in show["rows"].as_array().unwrap() {
        assert_eq!(row["live"]["done"], 1);
        assert_eq!(row["live"]["total"], 2);
        assert_eq!(row["live"]["stale"], true);
        assert_eq!(row["live"]["reason"], "app_missing");
    }
    assert_eq!(fixture.requests.len(), 2);
}

#[test]
fn reports_a_refused_status_snapshot_as_stale() {
    let mut fixture = Fixture::new();
    fixture.row("build", "workers");
    fixture.invoke(&["feeder", "set", "release", "workers", STATUS_SPEC]);
    fixture.status_reply = Some(json!({
        "type": "error", "code": "E_POLICY_DENIED", "message": "status refused"
    }));
    assert_stale(&fixture.invoke(&["show", "release"]), "host_refused");
    assert!(!fixture.stdout.contains("status refused"));
    assert_eq!(fixture.requests, vec![json!({"type": "status_snapshot"})]);
}

#[test]
fn a_status_timeout_keeps_available_file_counts() {
    let mut fixture = file_fixture();
    fixture.row("a-status", "workers");
    fixture.invoke(&["feeder", "set", "release", "workers", STATUS_SPEC]);
    fixture.status_reply = None;
    write_feed(fixture.state(), "build.json", br#"{"done":3,"total":5}"#);
    let show = fixture.invoke(&["show", "release"]);
    assert_stale(&show, "host_refused");
    assert_eq!(show["rows"][1]["live"]["done"], 3);
    assert_eq!(fixture.requests.len(), 1);
}

#[test]
fn the_service_reads_file_and_status_feeders_through_the_daemon() {
    let Some(env) = service::setup() else { return };
    for app in ["worker-1", "worker-2"] {
        let started = env.start(app, "cmd", "/bin/sleep", &["120"], &env.project());
        assert_eq!(started["type"], "started", "{started}");
        assert!(env.wait_state(app, "running"), "{:?}", env.app(app));
    }
    let stopped = env.cli_raw(&["stop", "worker-2"]);
    assert_eq!(stopped.code, 0, "{}", stopped.all());
    assert!(
        env.wait_state("worker-2", "stopped"),
        "{:?}",
        env.app("worker-2")
    );

    let state = env.adapter_state_dir("ledger");
    let store = Store::open(&state, "release").unwrap();
    for (id, feeder) in [("build", "progress"), ("workers", "status")] {
        let mut row = common::row(id, 2, 0, RowState::Open);
        row.feeder = Some(feeder.into());
        store.change(Change::Add(row), false).unwrap();
    }

    for (id, spec) in [("progress", FILE_SPEC), ("status", STATUS_SPEC)] {
        service::result(service::invoke(
            &env,
            &[],
            &["feeder", "set", "release", id, spec],
        ));
    }
    write_feed(&state, "build.json", br#"{"done":4,"total":6}"#);

    let before = store.read().unwrap().snapshot;
    let show = service::result(service::invoke(&env, &[], &["show", "release"]));
    assert_eq!(show["rows"][0]["live"]["done"], 4, "{show}");
    assert_eq!(show["rows"][0]["live"]["total"], 6);
    assert_eq!(show["rows"][1]["live"]["done"], 1, "{show}");
    assert_eq!(show["rows"][1]["live"]["total"], 2);
    assert_eq!(show["rows"][1]["live"]["stale"], false);
    assert_eq!(show["percent"], 0);
    assert_eq!(store.read().unwrap().snapshot, before);
    assert_eq!(env.app("worker-1").unwrap()["state"]["status"], "running");
    assert_eq!(env.app("worker-2").unwrap()["state"]["status"], "stopped");

    for argv in [
        &["feeder", "set", "release", "progress", FILE_SPEC][..],
        &["feeder", "remove", "release", "progress"][..],
    ] {
        let refused = service::agent_rpc(
            &env,
            json!({
                "type": "adapter", "op": "invoke", "verb": "ledger", "cwd": env.project(), "argv": argv,
            }),
        );
        assert_eq!(refused["code"], "E_POLICY_DENIED", "{refused}");
    }
}

#[test]
fn exports_counts_without_feeder_file_or_app_names() {
    const FILE_CANARY: &str = "CANARY-PROGRESS-7f3a.json";
    const APP_CANARY: &str = "CANARY-WORKER-7f3a";
    let mut fixture = Fixture::new();
    let file = json!({
        "kind": "file", "file": FILE_CANARY, "done": "/done", "total": "/total", "max_age_secs": 600,
    });
    let status = json!({
        "kind": "status", "apps": [APP_CANARY, "missing-worker"], "count": "running", "max_age_secs": 120,
    });
    fixture.row("build", "file");
    fixture.row("workers", "status");
    fixture.invoke(&["feeder", "set", "release", "file", &file.to_string()]);
    fixture.invoke(&["feeder", "set", "release", "status", &status.to_string()]);
    write_feed(fixture.state(), FILE_CANARY, br#"{"done":2,"total":3}"#);
    fixture.status_reply = Some(json!({
        "type": "status_snapshot", "apps": [{"name": APP_CANARY, "state": "running"}]
    }));

    for format in ["json", "md", "chat", "bar"] {
        let page = fixture.invoke(&["export", "release", "--format", format]);
        for canary in [FILE_CANARY, APP_CANARY] {
            assert!(!page.to_string().contains(canary));
            assert!(!fixture.stdout.contains(canary), "{}", fixture.stdout);
        }
        let rows = page["rows"].as_array().unwrap();
        assert_eq!(
            rows[0]["live"],
            json!({"done": 2, "total": 3, "stale": false, "reason": null})
        );
        assert_eq!(
            rows[1]["live"],
            json!({"done": 1, "total": 2, "stale": true, "reason": "app_missing"})
        );
        if format != "json" {
            assert!(fixture.stdout.contains("live 2/3"), "{}", fixture.stdout);
            assert!(fixture.stdout.contains("app_missing"), "{}", fixture.stdout);
        }
    }
    assert_eq!(fixture.requests.len(), 4);
}
