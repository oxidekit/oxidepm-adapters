mod support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use oxidepm_adapter_kit::state::StateDir;
use oxidepm_runtime_testkit::Adapter;
use serde_json::{json, Value};

use support::{assert_confined, enable, fixture_manifest, import};

const PROBE: &str = "secrets-source-probe";

fn select(state: &StateDir, source: &Path) {
    let path = source.to_str().unwrap();
    state.write_private("policy.toml", format!(
        "[secret.Sample]\nbackend = 'envfile'\nkey = '{path}#TOKEN'\npurpose = 'fixture'\napps = ['sample']\n"
    ).as_bytes()).unwrap();
}

#[test]
fn disposable_sandbox_reads_the_private_source_and_refuses_a_link_or_other_root() {
    let mut adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-secrets-source-probe"),
    );
    let mut manifest = fixture_manifest(&adapter.manifest);
    manifest["name"] = json!(PROBE);
    manifest["exec"] = json!(format!("oxidepm-{PROBE}"));
    manifest["provides"]["verbs"][0]["name"] = json!(PROBE);
    adapter.name = PROBE.into();
    adapter.exec_name = format!("oxidepm-{PROBE}");
    adapter.manifest = manifest.to_string();

    let (env, fingerprint) = import(&adapter);
    let start = enable(&env, PROBE, &fingerprint);
    assert_eq!(start.code, 0, "{}", start.all());
    assert_confined(&env, PROBE);
    let state_dir = env.adapter_state_dir(PROBE);
    let state = StateDir::open(&state_dir).unwrap();
    let source = state_dir.join("token.env");
    state
        .write_private("token.env", b"TOKEN=SYNTHETIC_LOCAL_VALUE\n")
        .unwrap();
    select(&state, &source);

    let invoke = |code| {
        let output = env.cli_raw(&["--json", PROBE]);
        assert_eq!(output.code, code, "{}", output.all());
        assert!(!output.all().contains("SYNTHETIC_"));
        serde_json::from_str::<Value>(&output.stdout).unwrap()["result"].clone()
    };
    assert_eq!(invoke(0), json!({"matches":true}));

    let outside = env.project().join("outside.env");
    StateDir::open(env.project())
        .unwrap()
        .write_private("outside.env", b"TOKEN=SYNTHETIC_OUTSIDE_VALUE\n")
        .unwrap();
    fs::remove_file(&source).unwrap();
    symlink(&outside, &source).unwrap();
    assert_eq!(invoke(1), json!({"code":"file_refused"}));
    select(&state, &outside);
    assert_eq!(invoke(1), json!({"code":"outside_state"}));
    assert!(!env.daemon_stderr().contains("SYNTHETIC_"));
}
