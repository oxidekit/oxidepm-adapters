use std::fs;

use oxidepm_runtime_testkit::{wait_for, Adapter, Env};
use serde_json::{json, Value};

pub fn install(config: &str) -> (Env, String) {
    let env = Env::bare(&[]);
    let fingerprint = import(&env, config);
    (env, fingerprint)
}

pub fn import(env: &Env, config: &str) -> String {
    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-sentinel"),
    );
    let package = adapter.package();
    let archive = env.dir.path().join("sentinel.tar.gz");
    fs::write(&archive, package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());
    let path = env.adapter_state_dir("sentinel");
    fs::write(path.join("config.toml"), config).unwrap();
    package.fingerprint
}

pub fn enable(env: &Env, fingerprint: &str, host_args: &[&str]) -> bool {
    let grant = env.rpc(json!({"type": "daemon_status"}));
    let unix_enforced = grant["sandbox"]["landlock_unix_connect"].as_bool().unwrap();
    let mut args = vec!["adapter", "enable", "sentinel", "--accept", fingerprint];
    args.extend_from_slice(host_args);
    let run = env.cli_raw(&args);
    if !unix_enforced {
        assert_ne!(run.code, 0, "{}", run.all());
        assert!(
            run.all()
                .contains("requires the sandbox to enforce network"),
            "{}",
            run.all()
        );
        return false;
    }
    assert_eq!(run.code, 0, "{}\n{}", run.all(), env.daemon_stderr());
    assert!(
        wait_for(15, || {
            result(env, &["status"]).is_some_and(|value| value["source"] == "ready")
        }),
        "Sentinel did not get its first snapshot: {}\n{}",
        env.cli_raw(&["sentinel", "status"]).all(),
        env.daemon_stderr()
    );
    true
}

pub fn result(env: &Env, args: &[&str]) -> Option<Value> {
    let mut command = vec!["--json", "sentinel"];
    command.extend_from_slice(args);
    let run = env.cli_raw(&command);
    (run.code == 0).then(|| serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone())
}
