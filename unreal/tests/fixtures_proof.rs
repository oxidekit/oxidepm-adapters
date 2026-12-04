use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

struct Project {
    _dir: tempfile::TempDir,
    cwd: PathBuf,
    state: PathBuf,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let state = dir.path().join("state");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir(&state).unwrap();
        Self {
            _dir: dir,
            cwd,
            state,
        }
    }

    fn invoke(&self, verb: &str, argv: &[&str], dry_run: bool) -> (i64, Value) {
        let mut adapter = Command::new(env!("CARGO_BIN_EXE_oxidepm-unreal"))
            .current_dir(&self.cwd)
            .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
            .env("OXIDEPM_HOME", &self.state)
            .env("FAKE_MODE", "nonzero")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = adapter.stdin.take().unwrap();
        let stdout = adapter.stdout.take().unwrap();
        for frame in [
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocols": [1],
                    "grant": { "level": "read", "scope": "all" },
                    "paths": { "state": self.state },
                    "limits": { "max_line": 262144, "max_in_flight": 32, "event_queue": 1024 }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "command.invoke",
                "params": {
                    "verb": verb, "argv": argv, "cwd": self.cwd, "dry_run": dry_run,
                    "actor": { "class": "local", "label": "test" }
                }
            }),
        ] {
            writeln!(input, "{frame}").unwrap();
        }
        let reply = BufReader::new(stdout)
            .lines()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
            .find(|frame| frame["id"] == 2);
        drop(input);
        assert!(adapter.wait().unwrap().success());
        let reply = reply.expect("command response");
        let result = &reply["result"];
        (
            result["exit_code"].as_i64().expect("command exit code"),
            result["result"].clone(),
        )
    }
}

#[test]
fn the_manifest_routes_only_declared_verbs() {
    let manifest: Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    let verbs = manifest["provides"]["verbs"].as_array().unwrap();
    assert_eq!(
        verbs
            .iter()
            .map(|verb| verb["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["unreal", "unreal-package", "unreal-fixture"]
    );
    assert!(verbs
        .iter()
        .all(|verb| verb["args_summary"].as_str().unwrap().len() <= 120));
    let fixture = &verbs[2];
    assert_eq!(fixture["args_summary"], "run SPEC");
    assert_eq!(fixture["tier"], "caution");
    assert_eq!(fixture["mode"], "relayed");
    assert_eq!(fixture["dry_run"], true);
    assert_eq!(fixture["writes"], true);
    assert_eq!(fixture["max_runtime_secs"], 3600);

    let project = Project::new();
    for (verb, usage) in [
        ("unreal", "usage: unreal "),
        ("unreal-package", "unreal-package retain"),
        ("unreal-fixture", "unreal-fixture run SPEC"),
    ] {
        let (code, result) = project.invoke(verb, &["--help"], true);
        assert_eq!(code, 0, "{result}");
        assert!(
            result["usage"].as_str().unwrap().contains(usage),
            "{result}"
        );
    }
    let (code, result) = project.invoke("unreal-other", &["--help"], true);
    assert_eq!(code, 2, "{result}");
    assert!(
        result["error"].as_str().unwrap().contains("unknown verb"),
        "{result}"
    );
}
