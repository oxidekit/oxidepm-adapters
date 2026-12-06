mod support;

use oxidepm_adapter_kit::state::StateDir;
use oxidepm_runtime_testkit::{Adapter, Env, Run};
use serde_json::{json, Value};
use support::{assert_confined, enable, import};

const NAME: &str = "secrets";
const PURPOSE: &str = "Read fixture metadata";
const POLICY: &str = r#"
[secret.Build]
backend = "envfile"
key = "/fixture/values.env#TOKEN"
purpose = "Read fixture metadata"
apps = ["build-job"]
exec = ["/opt/fixture", "fixture-argv-marker"]
ttl_secs = 90
max_uses = 2
"#;

fn setup() -> Option<Env> {
    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-secrets"),
    );
    let (env, fingerprint) = import(&adapter);
    let enabled = enable(&env, NAME, &fingerprint);
    if !env.rpc(json!({"type": "daemon_status"}))["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap()
    {
        assert_ne!(enabled.code, 0, "{}", enabled.all());
        assert!(
            enabled
                .all()
                .contains("requires the sandbox to enforce network"),
            "{}",
            enabled.all()
        );
        assert_eq!(support::info(&env, NAME)["enabled"], false);
        return None;
    }
    assert_eq!(enabled.code, 0, "{}", enabled.all());
    assert_confined(&env, NAME);
    write_policy(&env, POLICY);
    Some(env)
}

fn write_policy(env: &Env, policy: &str) {
    StateDir::open(env.adapter_state_dir(NAME))
        .unwrap()
        .write_private("policy.toml", policy.as_bytes())
        .unwrap();
}

fn invoke(env: &Env, args: &[&str]) -> Run {
    let mut command = vec!["--json", NAME];
    command.extend_from_slice(args);
    env.cli_raw(&command)
}

fn result(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

#[test]
fn request_creates_one_approval_bound_to_the_digest() {
    let Some(env) = setup() else { return };
    let request = result(invoke(
        &env,
        &[
            "request",
            "Build",
            "--purpose",
            PURPOSE,
            "--run",
            "--ttl",
            "120",
        ],
    ));
    let id = request["requests"][0]["id"].as_str().unwrap();
    let approval = env.rpc(json!({"type": "approval.show", "id": id}))["approval"].clone();
    assert_eq!(approval["requester"], "adapter:secrets");
    assert_eq!(approval["kind"], "secrets.use");
    assert_eq!(approval["subject"], "Build for run");
    assert_eq!(approval["purpose"], PURPOSE);
    assert_eq!(approval["state"], "pending");
}
