mod common;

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
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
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
                Some("invoke.output") => {}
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
