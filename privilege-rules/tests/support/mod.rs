use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
use serde_json::{json, Value};

pub const NAME: &str = "privilege-rules";

fn imported(adapter: &Adapter) -> (Env, String) {
    let package = adapter.package();
    let env = Env::bare(&[]);
    let archive = env.dir.path().join("rules.tar.gz");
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

fn info(env: &Env) -> Value {
    let result = env.cli_raw(&["--json", "adapter", "info", NAME]);
    assert_eq!(result.code, 0, "{}", result.all());
    serde_json::from_str(&result.stdout).unwrap()
}

fn enable(env: &Env, fingerprint: &str) -> Run {
    env.cli_raw(&["adapter", "enable", NAME, "--accept", fingerprint])
}

pub fn successful(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

pub fn enabled() -> Env {
    let mut adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-privilege-rules"),
    );
    let (product, fingerprint) = imported(&adapter);
    let no_consent = product.cli_raw(&["adapter", "enable", NAME]);
    assert_ne!(no_consent.code, 0);
    assert!(
        no_consent.all().contains("needs your consent"),
        "{}",
        no_consent.all()
    );
    assert_eq!(info(&product)["enabled"], false);
    let has_pathname = product.rpc(json!({"type":"daemon_status"}))["sandbox"]
        ["landlock_unix_connect"]
        .as_bool()
        .unwrap();
    let real_enable = enable(&product, &fingerprint);
    let env = if has_pathname {
        assert_eq!(real_enable.code, 0, "{}", real_enable.all());
        product
    } else {
        assert_ne!(real_enable.code, 0);
        assert!(
            real_enable
                .all()
                .contains("requires the sandbox to enforce network"),
            "{}",
            real_enable.all()
        );
        assert_eq!(info(&product)["enabled"], false);
        // Exercise the same service under the filesystem and spawn probes on this kernel.
        let mut manifest: Value = serde_json::from_str(&adapter.manifest).unwrap();
        manifest["permissions"]["requires_enforcement"] = json!(["fs_read", "fs_write", "spawn"]);
        adapter.manifest = manifest.to_string();
        let (fixture, fingerprint) = imported(&adapter);
        let run = enable(&fixture, &fingerprint);
        assert_eq!(run.code, 0, "{}", run.all());
        fixture
    };
    assert!(
        wait_for(10, || info(&env)["state"] == "ready"),
        "{}",
        env.daemon_stderr()
    );
    let info = info(&env);
    assert_eq!(info["enforced"]["allow_unenforced"], false);
    for needed in ["fs_read", "fs_write", "spawn"] {
        assert!(info["enforced"]["enforced"]
            .as_array()
            .unwrap()
            .contains(&json!(needed)));
    }

    env
}

pub fn approve(env: &Env, id: &str) {
    let mut approval = Command::new("script")
        .args([
            "-q",
            "-e",
            "-c",
            "exec \"$FIXTURE_CLI\" approvals approve \"$FIXTURE_APPROVAL\"",
            "/dev/null",
        ])
        .env("FIXTURE_CLI", &core_bins().cli)
        .env("FIXTURE_APPROVAL", id)
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env_remove("OXIDEPM_ACTOR")
        .current_dir(env.project())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    approval
        .stdin
        .take()
        .unwrap()
        .write_all(b"approve\n")
        .unwrap();
    let approved = approval.wait_with_output().unwrap();
    assert!(
        approved.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&approved.stdout),
        String::from_utf8_lossy(&approved.stderr)
    );
}
