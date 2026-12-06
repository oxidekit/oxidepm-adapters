mod support;

use std::fs;
use std::process::{Command, Stdio};

use oxidepm_adapter_kit::scrub::digest_hex;
use oxidepm_runtime_testkit::{core_bins, Env};
use serde_json::{json, Value};
use support::{approve, invoke, program, result, write_policy, write_private, NAME};

const PURPOSE: &str = "Read demo metadata";
const VALUE: &str = "demo-same-user-value-0001";

fn policy(env: &Env, purpose: &str) -> String {
    let state = env.adapter_state_dir(NAME);
    format!(
        "[secret.Demo]\nbackend = \"envfile\"\nkey = \"{}/values.env#TOKEN\"\npurpose = \"{purpose}\"\napps = [\"demo-app\"]\nexec = [\"{}\"]\nttl_secs = 90\n",
        state.display(),
        program("true"),
    )
}

fn setup() -> Option<Env> {
    let env = support::service()?;
    write_private(&env, "values.env", format!("TOKEN={VALUE}\n").as_bytes());
    write_policy(&env, &policy(&env, PURPOSE));
    Some(env)
}

fn inbox(env: &Env) -> Vec<Value> {
    env.rpc(json!({"type": "approval.list"}))["approvals"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn same_user_process_without_agent_identity_can_read_secret_edit_policy_and_run_status() {
    let Some(env) = setup() else { return };
    assert!(inbox(&env).is_empty());

    let state = fs::canonicalize(env.adapter_state_dir(NAME)).unwrap();
    let envfile = state.join("values.env");
    let policy_path = state.join("policy.toml");
    let edited_policy = policy(&env, "Edited by same-user process");
    let expected_digest = digest_hex(edited_policy.as_bytes());

    let script = concat!(
        r#"set -eu; "#,
        r#"val=$(cat "$1"); "#,
        r#"echo "envfile_read=$val"; "#,
        r#"before=$(cat "$2"); "#,
        r#"test -n "$before"; "#,
        r#"printf '%s' "$4" > "$2"; "#,
        r#"chmod 0600 "$2"; "#,
        r#"echo "policy_edited=yes"; "#,
        r#"out=$("$3" --json secrets status); "#,
        r#"echo "status_exit=0"; "#,
        r#"echo "---STATUS_JSON---"; "#,
        r#"printf '%s\n' "$out""#,
    );

    let output = Command::new(program("bash"))
        .args([
            "-c",
            script,
            "same-user-demo",
            envfile.to_str().unwrap(),
            policy_path.to_str().unwrap(),
            core_bins().cli.to_str().unwrap(),
            &edited_policy,
        ])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env_remove("OXIDEPM_ACTOR")
        .current_dir(env.project())
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let (summary, json_body) = stdout
        .split_once("---STATUS_JSON---\n")
        .expect("status json marker missing");

    // Print the observed lines so docs can quote the real integration test output.
    for line in summary.lines() {
        println!("{line}");
    }

    assert!(summary.contains(&format!("envfile_read=TOKEN={VALUE}")));
    assert!(summary.contains("policy_edited=yes"));
    assert!(summary.contains("status_exit=0"));
    let status: Value = serde_json::from_str(json_body).unwrap();
    assert_eq!(status["result"]["entries"], 1);
    assert_eq!(status["result"]["policy_sha256"], expected_digest);
    println!("status_policy_matches_edit=yes");

    // No approval was ever created or approved.
    assert!(inbox(&env).is_empty());
    assert_eq!(fs::read_to_string(&policy_path).unwrap(), edited_policy);
}

#[test]
fn same_user_process_declaring_ai_actor_is_refused_by_every_secrets_verb() {
    let Some(env) = setup() else { return };
    let initial_env = fs::read(env.adapter_state_dir(NAME).join("values.env")).unwrap();

    let use_id = result(invoke(
        &env,
        &["request", "Demo", "--purpose", PURPOSE, "--run"],
    ))["requests"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    approve(&env, &use_id);

    let rotate_id = result(invoke(&env, &["rotate", "Demo"]))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    approve(&env, &rotate_id);

    let cases: [(&str, Vec<&str>); 8] = [
        ("status", vec!["secrets", "status"]),
        ("list", vec!["secrets", "list"]),
        ("policy check", vec!["secrets", "policy", "check"]),
        (
            "request",
            vec!["secrets", "request", "Demo", "--purpose", PURPOSE, "--run"],
        ),
        ("use", vec!["secrets", "use", &use_id]),
        ("cancel", vec!["secrets", "cancel", &use_id]),
        ("rotate", vec!["secrets", "rotate", "Demo"]),
        ("rotate-apply", vec!["secrets", "rotate-apply", &rotate_id]),
    ];

    for (label, args) in &cases {
        let output = Command::new(&core_bins().cli)
            .args(args)
            .env("HOME", &env.home)
            .env("OXIDEPM_HOME", &env.home)
            .env("OXIDEPM_ACTOR", "ai:demo")
            .current_dir(env.project())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "verb {label} unexpectedly succeeded for OXIDEPM_ACTOR=ai:demo:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("caution verb") || stderr.contains("E_POLICY_DENIED"),
            "verb {label} stderr did not show policy refusal: {stderr}"
        );
        assert!(!stdout.contains(VALUE));
        println!(
            "ai:demo {label} -> refused (exit {})",
            output.status.code().unwrap_or(1)
        );
    }

    // Nothing was consumed or modified.
    assert_eq!(
        fs::read(env.adapter_state_dir(NAME).join("values.env")).unwrap(),
        initial_env
    );
    assert_eq!(inbox(&env).len(), 2);
}
