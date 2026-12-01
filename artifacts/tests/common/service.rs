use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use oxidepm_runtime_testkit::{Adapter, Env, Run};
use serde_json::{json, Value};

pub fn setup() -> Option<Env> {
    let env = Env::bare(&[]);
    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-artifacts"),
    );
    let package = adapter.package();
    let archive = env.dir.path().join("artifacts.tar.gz");
    fs::write(&archive, package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());

    let status = env.rpc(json!({"type": "daemon_status"}));
    let enforced = status["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap();
    if std::env::var("OXIDEPM_TEST_LANDLOCK_ABI").as_deref() == Ok("8") {
        assert!(!enforced, "{status}");
    }
    let enable = env.cli_raw(&[
        "adapter",
        "enable",
        "artifacts",
        "--accept",
        &package.fingerprint,
    ]);
    if !enforced {
        assert_ne!(enable.code, 0, "{}", enable.all());
        assert!(
            enable
                .all()
                .contains("requires the sandbox to enforce network"),
            "{}",
            enable.all()
        );
        return None;
    }
    assert_eq!(enable.code, 0, "{}\n{}", enable.all(), env.daemon_stderr());
    Some(env)
}

pub fn invoke(env: &Env, options: &[&str], argv: &[&str]) -> Run {
    let mut args = vec!["--json"];
    args.extend_from_slice(options);
    args.push("artifacts");
    args.extend_from_slice(argv);
    env.cli_raw(&args)
}

pub fn result(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

#[allow(dead_code)]
pub fn agent_rpc(env: &Env, request: Value) -> Value {
    let mut socket = UnixStream::connect(env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let envelope = json!({
        "protocol": 2,
        "request_id": "artifacts",
        "actor": "ai:builder",
        "request": request,
    });
    writeln!(socket, "{envelope}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    serde_json::from_str::<Value>(&line).unwrap()["response"].clone()
}
