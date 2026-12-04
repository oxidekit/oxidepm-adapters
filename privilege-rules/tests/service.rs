use std::fs;
use std::process::{Command, Stdio};

use chrono::{TimeDelta, Utc};
use oxidepm_adapter_kit::state::StateDir;
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
use serde_json::{json, Value};

const NAME: &str = "privilege-rules";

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

fn successful(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

#[test]
fn drafts_are_generated_only_by_a_consented_human_in_the_private_state_directory() {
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

    let state_path = env.adapter_state_dir(NAME);
    let state = StateDir::open(&state_path).unwrap();
    state.write_private("commands.json", br#"{
        "grantee":"operator","commands":[{"id":"SAMPLE","program":"/opt/fixture/sample","args":[],"run_as":"root"}]
    }"#).unwrap();
    let expiry = (Utc::now() + TimeDelta::hours(2)).to_rfc3339();
    let added = successful(env.cli_raw(&[
        "--json",
        NAME,
        "add",
        "SAMPLE",
        "--tag",
        "sample",
        "--reason",
        "Fixture draft",
        "--expires",
        &expiry,
    ]));
    assert_eq!(added["id"], "SAMPLE");

    let agent = Command::new(&core_bins().cli)
        .args([NAME, "generate"])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env("OXIDEPM_ACTOR", "ai:x")
        .current_dir(env.project())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!agent.status.success());
    assert!(String::from_utf8_lossy(&agent.stderr).contains("it is a caution verb"));
    assert!(!state_path.join("generated").exists());
    let generated = successful(env.cli_raw(&["--json", NAME, "generate"]));
    assert_eq!(generated["validation"], "unvalidated");
    assert!(state_path.join("generated/50-oxidepm-operator").is_file());
    assert!(!env.project().join("generated").exists());
}
