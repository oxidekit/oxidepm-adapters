use std::io::Write;
use std::process::{Command, Stdio};

use oxidepm_runtime_testkit::{Adapter, Env};
use serde_json::{json, Value};

const EXE: &str = env!("CARGO_BIN_EXE_oxidepm-guard");
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn adapter() -> Adapter {
    Adapter::new(env!("CARGO_MANIFEST_DIR"), EXE)
}

fn initialize(state: &std::path::Path) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocols": [1],
            "host": { "name": "oxidepmd", "version": VERSION },
            "adapter": { "name": "guard", "version": VERSION },
            "kind": "service",
            "grant": { "level": "read", "scope": "opted-in" },
            "paths": { "state": state },
            "limits": { "max_line": 262144, "max_in_flight": 32, "event_queue": 1024 }
        }
    })
}

// Exercise ping and shutdown without waiting for the daemon's keepalive interval.
#[test]
fn answers_initialize_ping_and_shutdown() {
    let state = tempfile::tempdir().unwrap();
    let mut child = Command::new(EXE)
        .current_dir(state.path())
        .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
        .env("OXIDEPM_HOME", state.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let sent = (|| -> std::io::Result<()> {
        writeln!(input, "{}", initialize(state.path()))?;
        writeln!(
            input,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping", "params": {} })
        )?;
        writeln!(
            input,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {} })
        )
    })();
    drop(input);
    let output = child.wait_with_output().unwrap();
    sent.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        replies,
        [
            json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocol": 1, "name": "guard", "version": VERSION } }),
            json!({ "jsonrpc": "2.0", "id": 2, "result": {} }),
            json!({ "jsonrpc": "2.0", "id": 3, "result": {} }),
        ]
    );
}

#[test]
fn serves_status_and_explain_in_the_sandbox() {
    let env = Env::new(&adapter());
    assert_eq!(env.adapter_info()["state"], "ready");

    let status = env.cli(&["guard", "status"]);
    assert_eq!(status.code, 0, "{}", status.all());
    assert_eq!(
        serde_json::from_str::<Value>(&status.stdout).unwrap(),
        json!({ "schema_version": 1 })
    );
    let status = env.cli(&["guard", "status", "--json"]);
    assert_eq!(status.code, 0, "{}", status.all());
    assert_eq!(
        serde_json::from_str::<Value>(&status.stdout).unwrap(),
        json!({ "exit_code": 0, "result": { "schema_version": 1 } })
    );

    let explain = env.cli(&["guard", "explain"]);
    assert_eq!(explain.code, 0, "{}", explain.all());
    assert_eq!(explain.stdout, "Guard has no decisions to explain.\n");

    for command in ["gate", "ledger", "space", "hold", "yield"] {
        let reply = env.cli(&["guard", command]);
        assert_eq!(reply.code, 2, "{}", reply.all());
        assert!(
            reply
                .stderr
                .contains(&format!("{command} is not available yet")),
            "{}",
            reply.all()
        );
    }
}
