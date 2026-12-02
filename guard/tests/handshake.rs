use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use oxidepm_runtime_testkit::{wait_for, Adapter, Env};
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
    let frames: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let (requests, replies): (Vec<_>, Vec<_>) = frames
        .into_iter()
        .partition(|frame| frame.get("method").is_some());
    assert!(requests.len() <= 1, "{requests:?}");
    if let Some(request) = requests.first() {
        assert_eq!(request["method"], "host.request");
        assert_eq!(
            request["params"]["request"],
            json!({"type":"clear_hold", "app":{"by":"all"}})
        );
    }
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
fn admission_grant_requires_explicit_consent() {
    let env = Env::bare(&[]);
    let package = adapter().package();
    let archive = env.dir.path().join("guard.tar.gz");
    fs::write(&archive, &package.archive).unwrap();
    let imported = env.cli(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());

    let preview = env.cli(&["adapter", "enable", "guard", "--yes"]);
    assert_ne!(preview.code, 0, "{}", preview.all());
    assert!(preview.all().contains("app holds"), "{}", preview.all());
    assert!(
        preview.all().contains(&package.fingerprint),
        "{}",
        preview.all()
    );
    let info = env.cli(&["--json", "adapter", "info", "guard"]);
    let info: Value = serde_json::from_str(&info.stdout).unwrap();
    assert_eq!(info["enabled"], false, "{info}");

    let enabled = env.cli(&[
        "adapter",
        "enable",
        "guard",
        "--accept",
        &package.fingerprint,
    ]);
    assert_eq!(enabled.code, 0, "{}", enabled.all());
    let info = env.cli(&["--json", "adapter", "info", "guard"]);
    let info: Value = serde_json::from_str(&info.stdout).unwrap();
    assert_eq!(info["enabled"], true, "{info}");
    assert_eq!(
        info["grant"]["host"],
        json!({"level":"read", "scope":"opted-in", "admission":true}),
        "{info}"
    );
}

#[test]
fn serves_status_and_explain_in_the_sandbox() {
    let env = Env::new(&adapter());
    assert_eq!(env.adapter_info()["state"], "ready");
    let path = env.adapter_state_dir("guard").join("state.json");
    assert!(wait_for(5, || path.exists()));
    let state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(state["schema_version"], 2, "{state}");
    assert_eq!(state["snapshot"]["state"], "ok", "{state}");
    assert!(state["snapshot"]["metrics"].is_object(), "{state}");

    let status = env.cli(&["guard", "status"]);
    assert_eq!(status.code, 0, "{}", status.all());
    let plain: Value = serde_json::from_str(&status.stdout).unwrap();
    let status = env.cli(&["guard", "status", "--json"]);
    assert_eq!(status.code, 0, "{}", status.all());
    let envelope: Value = serde_json::from_str(&status.stdout).unwrap();
    assert_eq!(envelope["exit_code"], 0, "{envelope}");
    for status in [&plain, &envelope["result"]] {
        assert_eq!(status["schema_version"], 2, "{status}");
        assert_eq!(status["state"], "ok", "{status}");
        assert_eq!(status["metrics"].as_object().unwrap().len(), 11, "{status}");
        assert_eq!(status["slots"], json!({}), "{status}");
        assert_eq!(status["slot_reasons"], json!([]), "{status}");
    }

    let explain = env.cli(&["guard", "explain"]);
    assert_eq!(explain.code, 0, "{}", explain.all());
    for (line, name) in explain
        .stdout
        .lines()
        .zip(plain["metrics"].as_object().unwrap().keys())
    {
        assert!(line.starts_with(&format!("{name}: ")), "{line}");
    }
    assert_eq!(explain.stdout.lines().count(), 11, "{}", explain.all());

    let gate = env.cli(&["guard", "gate"]);
    assert_eq!(gate.code, 0, "{}", gate.all());
    assert_eq!(gate.stdout, "No slot pools configured.\n");

    let hold = env.cli(&["guard", "hold"]);
    assert_eq!(hold.code, 2, "{}", hold.all());
    assert!(
        hold.stderr.contains("Usage: oxidepm guard hold add"),
        "{}",
        hold.all()
    );

    let ledger = env.cli(&["guard", "ledger"]);
    assert_eq!(ledger.code, 0, "{}", ledger.all());
    assert_eq!(ledger.stdout, "No ledger lanes are configured.\n");

    let space = env.cli(&["guard", "space"]);
    assert_eq!(space.code, 0, "{}", space.all());
    assert_eq!(space.stdout, "No btrfs space checks configured.\n");

    let discovery = env.cli(&["--json", "guard", "space", "--discover"]);
    assert_eq!(discovery.code, 0, "{}", discovery.all());
    let discovery: Value = serde_json::from_str(&discovery.stdout).unwrap();
    assert!(discovery["result"]["filesystems"].is_array(), "{discovery}");

    let usage = env.cli(&["guard", "yield"]);
    assert_eq!(usage.code, 2, "{}", usage.all());
    assert!(
        usage.stderr.starts_with("Usage: oxidepm guard yield start"),
        "{}",
        usage.all()
    );
    let yields = env.cli(&["guard", "yield", "list"]);
    assert_eq!(yields.code, 0, "{}", yields.all());
    assert_eq!(yields.stdout, "No active yields.\n");
}

#[test]
fn publishes_configured_slot_counts_through_gate() {
    let mut env = Env::bare(&[]);
    let state = env.adapter_state_dir("guard");
    fs::write(
        state.join("config.toml"),
        r#"
        [slot_rules.build]
        min_slots = 1
        max_slots = 4

        [slot_rules.agents]
        min_slots = 2
        max_slots = 2
        "#,
    )
    .unwrap();
    env.install(&adapter());

    let gate = env.cli(&["guard", "gate"]);
    assert_eq!(gate.code, 0, "{}", gate.all());
    assert_eq!(gate.stdout, "agents 2\nbuild 4\n");

    let expected = json!({"agents": 2, "build": 4});
    for args in [
        ["guard", "gate", "--json"],
        ["--json", "guard", "gate"],
        ["guard", "status", "--json"],
    ] {
        let output = env.cli(&args);
        assert_eq!(output.code, 0, "{}", output.all());
        let envelope: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(envelope["exit_code"], 0, "{envelope}");
        assert_eq!(envelope["result"]["slots"], expected, "{envelope}");
    }

    let extra = env.cli(&["guard", "gate", "extra"]);
    assert_eq!(extra.code, 2, "{}", extra.all());
}

#[test]
fn samples_proc_and_mount_space_in_the_sandbox() {
    let mut env = Env::bare(&[]);
    let project = env.project();
    let config = format!(
        "sample_interval_seconds = 1\n[mounts]\nscratch = {project:?}\nmissing = {:?}\n",
        project.join("missing")
    );
    let state_dir = env.adapter_state_dir("guard");
    fs::write(state_dir.join("config.toml"), config).unwrap();

    let package = adapter();
    env.install(&package);

    let get_status = || {
        let output = env.cli(&["guard", "status", "--json"]);
        assert_eq!(output.code, 0, "{}", output.all());
        let envelope: Value = serde_json::from_str(&output.stdout).unwrap();
        envelope["result"].clone()
    };
    let mut status = Value::Null;
    assert!(
        wait_for(15, || {
            status = get_status();
            status["metrics"]["load_1m"]["value"].is_number()
        }),
        "{status}"
    );
    assert_eq!(status["state"], "ok", "{status}");
    let metrics = &status["metrics"];
    let disk = &metrics["disk_free_bytes.missing"];
    assert_eq!(disk["availability"], "unknown", "{disk}");
    assert!(disk["value"].is_null(), "{disk}");
    for name in [
        "load_1m",
        "load_5m",
        "load_15m",
        "ram_available_bytes",
        "swap_used_bytes",
        "disk_free_bytes.scratch",
    ] {
        assert!(metrics[name]["value"].is_number(), "{name}: {status}");
        assert_eq!(metrics[name]["availability"], "available", "{status}");
        assert_eq!(metrics[name]["sampler_stale"], false, "{status}");
    }
    let state: Value =
        serde_json::from_slice(&fs::read(state_dir.join("state.json")).unwrap()).unwrap();
    assert!(
        state["snapshot"]["metrics"]["load_1m"]["value"].is_number(),
        "{state}"
    );
    for resource in ["cpu", "memory", "io"] {
        for level in ["some", "full"] {
            let name = format!("psi_{resource}_{level}_avg10");
            let metric = &metrics[&name];
            match metric["availability"].as_str() {
                Some("available") => assert!(metric["value"].is_number(), "{metric}"),
                Some("unavailable") => assert!(metric["value"].is_null(), "{metric}"),
                _ => panic!("{name}: {metric}"),
            }
            assert_eq!(metric["sampler_stale"], false, "{metric}");
        }
    }

    fs::create_dir(project.join("missing")).unwrap();
    assert!(
        wait_for(15, || {
            status = get_status();
            status["metrics"]["disk_free_bytes.missing"]["value"].is_number()
        }),
        "{status}"
    );
}

#[test]
fn invalid_config_keeps_guard_disabled() {
    let env = Env::bare(&[]);
    let package = adapter().package();
    let archive = env.dir.path().join("guard.tar.gz");
    fs::write(&archive, &package.archive).unwrap();
    let imported = env.cli(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());

    let state = env.adapter_state_dir("guard");
    fs::write(state.join("config.toml"), "[floors]\nload_1m_max = 0.0\n").unwrap();
    let enabled = env.cli(&[
        "adapter",
        "enable",
        "guard",
        "--accept",
        &package.fingerprint,
    ]);
    assert_ne!(enabled.code, 0, "{}", enabled.all());

    let info = env.cli(&["--json", "adapter", "info", "guard"]);
    assert_eq!(info.code, 0, "{}", info.all());
    let info: Value = serde_json::from_str(&info.stdout).unwrap();
    assert_eq!(info["enabled"], false, "{info}");
    assert_eq!(info["state"], "disabled", "{info}");
    assert_ne!(env.cli(&["guard", "status"]).code, 0);
    assert!(!state.join("state.json").exists());

    let log = fs::read_to_string(env.home.join("adapter-logs/guard/stderr.log"))
        .unwrap_or_else(|error| panic!("missing Guard startup log: {error}\n{}", enabled.all()));
    assert!(log.contains("E_GUARD_CONFIG_LOAD"), "{log}");
}
