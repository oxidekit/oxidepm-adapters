use std::fs;

use oxidepm_runtime_testkit::{wait_for, Adapter, Env, Run};
use serde_json::{json, Value};

pub fn import(adapter: &Adapter) -> (Env, String) {
    let package = adapter.package();
    let env = Env::bare(&[]);
    let archive = env.dir.path().join("service.tar.gz");
    fs::write(&archive, package.archive).unwrap();
    let result = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(result.code, 0, "{}", result.all());
    (env, package.fingerprint)
}

pub fn info(env: &Env, name: &str) -> Value {
    let result = env.cli_raw(&["--json", "adapter", "info", name]);
    assert_eq!(result.code, 0, "{}", result.all());
    serde_json::from_str(&result.stdout).unwrap()
}

pub fn enable(env: &Env, name: &str, fingerprint: &str) -> Run {
    env.cli_raw(&["adapter", "enable", name, "--accept", fingerprint])
}

pub fn assert_confined(env: &Env, name: &str) {
    assert!(
        wait_for(10, || info(env, name)["state"] == "ready"),
        "{}",
        env.daemon_stderr()
    );
    let outcome = info(env, name);
    assert_eq!(outcome["enforced"]["allow_unenforced"], false);
    for needed in ["fs_read", "fs_write", "spawn"] {
        assert!(outcome["enforced"]["enforced"]
            .as_array()
            .unwrap()
            .contains(&json!(needed)));
    }
}

#[allow(dead_code)]
pub fn fixture_manifest(manifest: &str) -> Value {
    let mut manifest: Value = serde_json::from_str(manifest).unwrap();
    manifest["permissions"]["requires_enforcement"] = json!(["fs_read", "fs_write", "spawn"]);
    manifest
}
