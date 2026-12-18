use std::fs;
use std::sync::OnceLock;

use oxidepm_runtime_testkit::{Adapter, Env, Package, Run};
use serde_json::{json, Value};

use super as common;

pub fn setup(config: Option<&str>) -> Env {
    setup_with_env(config, &[])
}

/// Like `setup`, with these variables in the daemon's environment.
pub fn setup_with_env(config: Option<&str>, daemon_env: &[(&str, &str)]) -> Env {
    static PACKAGE: OnceLock<Package> = OnceLock::new();
    let env = Env::bare(daemon_env);
    if std::env::var("OXIDEPM_TEST_LANDLOCK_ABI").as_deref() == Ok("8") {
        let status = env.rpc(json!({"type": "daemon_status"}));
        assert_eq!(status["sandbox"]["landlock_abi"], 8, "{status}");
    }
    let package = PACKAGE.get_or_init(|| {
        Adapter::new(
            env!("CARGO_MANIFEST_DIR"),
            env!("CARGO_BIN_EXE_oxidepm-explainer"),
        )
        .package()
    });
    let archive = env.dir.path().join("explainer.tar.gz");
    fs::write(&archive, &package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());
    if let Some(config) = config {
        write_config(&env, config);
    }
    let refused = env.cli_raw(&["adapter", "enable", "explainer", "--yes"]);
    assert_eq!(refused.code, 2, "{}", refused.all());
    let refusal = refused.all();
    assert!(
        refusal.contains("asks for:") && refusal.contains("network = outbound"),
        "{refusal}"
    );
    let enabled = env.cli_raw(&[
        "adapter",
        "enable",
        "explainer",
        "--accept",
        &package.fingerprint,
    ]);
    assert_eq!(
        enabled.code,
        0,
        "{}\n{}",
        enabled.all(),
        env.daemon_stderr()
    );
    assert!(
        oxidepm_runtime_testkit::wait_for(30, || {
            let info = env.rpc(json!({"type": "adapter", "op": "info", "name": "explainer"}));
            info["adapter"]["state"] == "ready"
        }),
        "{}",
        env.daemon_stderr()
    );
    env
}

pub fn write_config(env: &Env, config: &str) {
    let state = env.adapter_state_dir("explainer");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("config.toml"), config).unwrap();
}

pub fn config(server: &common::Server, enabled: bool, calls: u32) -> String {
    format!(
        "[provider]\nenabled = {enabled}\nendpoint = {:?}\n[budget]\ndaily_calls = {calls}\n",
        server.endpoint()
    )
}

pub fn model(evidence: &str, summary: &str) -> common::Server {
    let answer = json!({
        "severity": "warning", "summary": summary, "evidence_ids": [evidence],
        "confidence": 0.8, "suggested_next_check": "Check the disk trend.", "recipient": "operator",
    });
    let reply = common::completion(&answer.to_string());
    common::serve(move |_| common::ok_json(&reply))
}

pub fn invoke(env: &Env, options: &[&str], argv: &[&str]) -> Run {
    let mut args = vec!["--json"];
    args.extend_from_slice(options);
    args.push("explain");
    args.extend_from_slice(argv);
    env.cli_raw(&args)
}

pub fn result(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

pub fn refused(run: Run, code: i32, message: &str) {
    assert_eq!(run.code, code, "{}", run.all());
    assert!(run.all().contains(message), "{}", run.all());
}
