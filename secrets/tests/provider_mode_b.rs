//! End-to-end spawn-time secret injection tests against the real daemon and secrets adapter.

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use oxidepm_adapter_kit::scrub::digest_hex;
use oxidepm_adapter_proto::messages::MAX_SECRET_VALUE_BYTES;
use oxidepm_core::{AppSpec, RestartMode, Runtime};
use oxidepm_runtime_testkit::{core_bins, wait_for, Env, Run};
use serde_json::{json, Value};
use support::{
    approval, approve, invoke, refused, result, uses, write_policy, write_private, NAME,
};

const PURPOSE: &str = "Database access for api";

fn policy_for(env: &Env, apps: &str, ttl_secs: u32) -> String {
    let state = env.adapter_state_dir(NAME);
    format!(
        "[secret.\"DB.Token\"]\nbackend = \"envfile\"\nkey = \"{}/values.env#TOKEN\"\npurpose = \"{PURPOSE}\"\napps = {apps}\nttl_secs = {ttl_secs}\nmax_uses = 4\n",
        state.display(),
    )
}

fn setup(value: &str, apps: &str) -> Option<Env> {
    let env = support::service()?;
    write_private(&env, "values.env", format!("TOKEN={value}\n").as_bytes());
    write_policy(&env, &policy_for(&env, apps, 300));
    Some(env)
}

fn write_app_config(
    env: &Env,
    file_name: &str,
    app_name: &str,
    script: &str,
    tags: &[&str],
    secret_env: &[(&str, &str)],
) -> PathBuf {
    let mut toml = format!(
        "[[apps]]\nname = {}\nruntime = \"cmd\"\nscript = \"/bin/sh\"\nargs = [\"-c\", {}]\nno_autorestart = true\n",
        serde_json::to_string(app_name).unwrap(),
        serde_json::to_string(script).unwrap(),
    );
    if !tags.is_empty() {
        toml.push_str(&format!(
            "tags = {}\n",
            serde_json::to_string(tags).unwrap()
        ));
    }
    if !secret_env.is_empty() {
        toml.push_str("\n[apps.secret_env]\n");
        for (env_key, secret_ref) in secret_env {
            toml.push_str(&format!(
                "{env_key} = {}\n",
                serde_json::to_string(secret_ref).unwrap()
            ));
        }
    }
    let path = env.project().join(file_name);
    fs::write(&path, toml).unwrap();
    path
}

fn start_config(env: &Env, config: &Path) -> Run {
    env.cli_raw(&["start", config.to_str().unwrap()])
}

fn make_spec(
    env: &Env,
    app_name: &str,
    script: &str,
    tags: &[&str],
    secret_env: &[(&str, &str)],
) -> AppSpec {
    let mut spec = AppSpec::new(
        app_name.into(),
        Runtime::CMD,
        "/bin/sh".into(),
        env.project(),
    );
    spec.args = vec!["-c".into(), script.into()];
    spec.restart_mode = RestartMode::Never;
    spec.tags = tags.iter().map(|t| (*t).into()).collect();
    for (env_key, secret_ref) in secret_env {
        spec.secret_env
            .insert((*env_key).into(), (*secret_ref).into());
    }
    spec
}

fn start_spec_rpc(
    env: &Env,
    app_name: &str,
    script: &str,
    tags: &[&str],
    secret_env: &[(&str, &str)],
) -> Value {
    let spec = make_spec(env, app_name, script, tags, secret_env);
    env.rpc(json!({
        "type": "start",
        "spec": spec,
    }))
}

fn restart_rpc(env: &Env, app_name: &str) -> Value {
    env.rpc(json!({
        "type": "restart",
        "selector": { "by": "name", "value": app_name },
    }))
}

fn request_app_grant(env: &Env, secret: &str, app_name: &str) -> String {
    let out = result(invoke(
        env,
        &["request", secret, "--purpose", PURPOSE, "--app", app_name],
    ));
    out["requests"][0]["id"].as_str().unwrap().into()
}

fn approved_app_grant(env: &Env, secret: &str, app_name: &str) -> String {
    let id = request_app_grant(env, secret, app_name);
    approve(env, &id);
    id
}

fn notes(env: &Env) -> Vec<String> {
    uses(env)["audit"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry.as_str().unwrap().to_owned())
        .collect()
}

fn contains_bytes(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

fn collect_files(root: &Path, skip: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect_files(&path, skip, out);
        } else if kind.is_file() && path != skip {
            out.push(path);
        }
    }
}

fn agent_rpc(env: &Env, request: Value) -> Value {
    let mut socket = UnixStream::connect(env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let envelope = json!({
        "protocol": 2,
        "request_id": "mode-b-agent-test",
        "actor": "ai:demo",
        "request": request,
    });
    writeln!(socket, "{envelope}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    serde_json::from_str::<Value>(&line).unwrap()["response"].clone()
}

fn cli_as_ai(env: &Env, args: &[&str]) -> Run {
    let out = Command::new(&core_bins().cli)
        .args(args)
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env("OXIDEPM_ACTOR", "ai:demo")
        .current_dir(env.project())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn wait_for_file(path: &Path) -> String {
    assert!(
        wait_for(10, || path.exists()),
        "timed out waiting for {}",
        path.display()
    );
    fs::read_to_string(path).unwrap()
}

fn check_env_script(marker: &str, result_file: &Path, keep_alive: bool) -> String {
    let expected = digest_hex(marker.as_bytes());
    let tail = if keep_alive { "; exec sleep 60" } else { "" };
    let tmp = format!("{}.tmp", result_file.display());
    // Compute SHA-256 of DB_TOKEN in the child and atomically write only "ok" or "mismatch".
    format!(
        "got=$(printf '%s' \"${{DB_TOKEN:-}}\" | sha256sum | cut -d' ' -f1); \
         if [ \"$got\" = \"{expected}\" ]; then echo ok > '{tmp}'; else echo \"mismatch:$got\" > '{tmp}'; fi; \
         mv '{tmp}' '{}' {tail}",
        result_file.display(),
    )
}

#[test]
fn app_starts_with_secret_env_resolved_by_secrets_adapter_and_consumes_once() {
    let marker = "MODEB-CONSUME-ONCE-MARKER-1001";
    let Some(env) = setup(marker, "[\"api\"]") else {
        return;
    };
    let id = approved_app_grant(&env, "DB.Token", "api");
    let check_file = env.project().join("check.txt");
    let config = write_app_config(
        &env,
        "api.toml",
        "api",
        &check_env_script(marker, &check_file, true),
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );

    let started = start_config(&env, &config);
    assert_eq!(started.code, 0, "{}", started.all());
    assert_eq!(wait_for_file(&check_file).trim(), "ok");

    assert_eq!(approval(&env, &id)["state"], "consumed");
    assert!(uses(&env)["batches"].as_array().unwrap().is_empty());
    assert!(notes(&env).contains(&format!("used DB.Token by api (approval {id}, use 1 of 1)")));

    // Restarting without a fresh approval must fail closed with E_SECRET_DENIED.
    fs::remove_file(&check_file).unwrap();
    let restart = restart_rpc(&env, "api");
    assert_eq!(restart["type"], "restarted", "{restart}");
    assert_eq!(restart["count"], 0, "{restart}");
    assert_eq!(
        restart["items"][0]["result"]["code"], "E_SECRET_DENIED",
        "{restart}"
    );
    assert!(
        !check_file.exists(),
        "child must not spawn without approval"
    );
}

#[test]
fn zero_leaks_across_show_status_logs_audit_and_state() {
    let marker = "MODEB-ZERO-LEAK-MARKER-2002";
    let Some(env) = setup(marker, "[\"api\"]") else {
        return;
    };
    let id = approved_app_grant(&env, "DB.Token", "api");
    let done_file = env.project().join("echoed.txt");
    let script = format!(
        "echo \"stdout-line=$DB_TOKEN\"; echo \"stderr-line=$DB_TOKEN\" >&2; echo done > '{}'",
        done_file.display()
    );
    let config = write_app_config(
        &env,
        "leak.toml",
        "api",
        &script,
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );

    let started = start_config(&env, &config);
    assert_eq!(started.code, 0, "{}", started.all());
    assert_eq!(wait_for_file(&done_file).trim(), "done");
    assert_eq!(approval(&env, &id)["state"], "consumed");

    // Wait for log capture to flush scrubbed lines to disk.
    assert!(
        wait_for(10, || {
            let logs = env.cli_raw(&["logs", "api", "--lines", "20"]);
            logs.stdout.contains("stdout-line=<redacted>")
                && logs.stdout.contains("stderr-line=<redacted>")
        }),
        "expected scrubbed stdout/stderr lines in logs: {}",
        env.cli_raw(&["logs", "api", "--lines", "20"]).all()
    );

    let logs = env.cli_raw(&["logs", "api", "--lines", "50"]);
    let show = env.cli_raw(&["show", "api"]);
    let show_reveal = env.cli_raw(&["show", "api", "--reveal"]);
    let show_json = env.cli_raw(&["--json", "show", "api"]);
    let status_json = env.cli_raw(&["status", "--json"]);
    let snapshot = env.rpc(json!({"type": "status_snapshot"}));
    let secrets_status = invoke(&env, &["status"]);

    for run in [
        &logs,
        &show,
        &show_reveal,
        &show_json,
        &status_json,
        &secrets_status,
    ] {
        assert_eq!(run.code, 0, "{}", run.all());
        assert!(
            !run.all().contains(marker),
            "secret leaked in CLI output: {}",
            run.all()
        );
    }
    assert!(!snapshot.to_string().contains(marker));
    assert!(!approval(&env, &id).to_string().contains(marker));
    assert!(!env.daemon_stderr().contains(marker));

    // Confirm the marker exists in the source envfile (positive control) and nowhere else on disk.
    let source = fs::canonicalize(env.adapter_state_dir(NAME).join("values.env")).unwrap();
    assert!(fs::read_to_string(&source).unwrap().contains(marker));

    // Flush daemon state to disk so state.db / WAL / audit are checked too.
    let saved = env.cli_raw(&["save"]);
    assert_eq!(saved.code, 0, "{}", saved.all());

    let mut files = Vec::new();
    collect_files(
        &fs::canonicalize(env.dir.path()).unwrap(),
        &source,
        &mut files,
    );
    assert!(files.iter().any(|p| p.ends_with("uses.json")));
    assert!(files.iter().any(|p| p.ends_with("audit.jsonl")));
    assert!(files.iter().any(|p| p.ends_with("state.db")));

    for path in files {
        let bytes = fs::read(&path).unwrap_or_default();
        assert!(
            !contains_bytes(&bytes, marker),
            "secret marker leaked into {}",
            path.display()
        );
    }
}

#[test]
fn unapproved_pending_or_revoked_grant_refuses_start() {
    let marker = "MODEB-UNAPPROVED-MARKER-3003";
    let Some(env) = setup(marker, "[\"api\"]") else {
        return;
    };
    let ran_file = env.project().join("ran.txt");
    let config = write_app_config(
        &env,
        "unapproved.toml",
        "api",
        &format!("echo ran > '{}'", ran_file.display()),
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );

    // (a) No request at all -> refused (E_SECRET_DENIED), no child spawned.
    let no_req_rpc = start_spec_rpc(
        &env,
        "api",
        &format!("echo ran > '{}'", ran_file.display()),
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );
    assert_eq!(no_req_rpc["code"], "E_SECRET_DENIED", "{no_req_rpc}");
    let no_req = start_config(&env, &config);
    assert_ne!(no_req.code, 0, "{}", no_req.all());
    assert!(
        no_req.all().contains("was denied by provider 'secrets'"),
        "{}",
        no_req.all()
    );
    assert!(!ran_file.exists());

    // (b) Pending request (not approved) -> refused (E_SECRET_DENIED), stays pending.
    let pending_id = request_app_grant(&env, "DB.Token", "api");
    let pending_rpc = start_spec_rpc(
        &env,
        "api",
        &format!("echo ran > '{}'", ran_file.display()),
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );
    assert_eq!(pending_rpc["code"], "E_SECRET_DENIED", "{pending_rpc}");
    assert_eq!(approval(&env, &pending_id)["state"], "pending");
    assert!(!ran_file.exists());

    // (c) Approved then cancelled -> refused (E_SECRET_DENIED), no child spawned.
    approve(&env, &pending_id);
    assert_eq!(
        result(invoke(&env, &["cancel", &pending_id]))["state"],
        "cancelled"
    );
    let cancelled_rpc = start_spec_rpc(
        &env,
        "api",
        &format!("echo ran > '{}'", ran_file.display()),
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );
    assert_eq!(cancelled_rpc["code"], "E_SECRET_DENIED", "{cancelled_rpc}");
    assert!(!ran_file.exists());
}

#[test]
fn unknown_reference_returns_secret_unknown() {
    let marker = "MODEB-UNKNOWN-REF-MARKER-4004";
    let Some(env) = setup(marker, "[\"api\"]") else {
        return;
    };
    let ran_file = env.project().join("ran.txt");
    let script = format!("echo ran > '{}'", ran_file.display());

    let reply = start_spec_rpc(&env, "api", &script, &[], &[("DB_TOKEN", "Missing.Ref")]);
    assert_eq!(reply["code"], "E_SECRET_UNKNOWN", "{reply}");
    assert!(!ran_file.exists());
    assert!(notes(&env).contains(&"provider unknown: Missing.Ref for api".to_owned()));
}

#[test]
fn policy_change_tag_removal_or_backend_failure_fails_closed() {
    let marker = "MODEB-POLICY-TAG-BACKEND-5005";
    let Some(env) = setup(marker, "[\"api\"]") else {
        return;
    };
    let check_file = env.project().join("check.txt");
    let script = check_env_script(marker, &check_file, false);
    let config = write_app_config(
        &env,
        "policy-test.toml",
        "api",
        &script,
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );

    // (a) Policy edited between approval and start -> refused, batch invalidated.
    let drifted_id = approved_app_grant(&env, "DB.Token", "api");
    write_policy(&env, &policy_for(&env, "[\"api\"]", 180));
    let drifted_start = start_spec_rpc(&env, "api", &script, &[], &[("DB_TOKEN", "DB.Token")]);
    assert_eq!(drifted_start["code"], "E_SECRET_DENIED", "{drifted_start}");
    assert!(uses(&env)["batches"].as_array().unwrap().is_empty());
    assert!(notes(&env).contains(&format!("policy changed: DB.Token (approval {drifted_id})")));
    assert!(!check_file.exists());

    // (b) Missing or overlong (> 8,192 bytes) envfile value -> refused AND approval stays approved.
    let backend_id = approved_app_grant(&env, "DB.Token", "api");
    let source = env.adapter_state_dir(NAME).join("values.env");
    fs::remove_file(&source).unwrap();
    let missing_start = start_spec_rpc(&env, "api", &script, &[], &[("DB_TOKEN", "DB.Token")]);
    assert_eq!(missing_start["code"], "E_SECRET_DENIED", "{missing_start}");
    assert_eq!(approval(&env, &backend_id)["state"], "approved");

    let overlong = "z".repeat(MAX_SECRET_VALUE_BYTES + 1);
    write_private(&env, "values.env", format!("TOKEN={overlong}\n").as_bytes());
    let overlong_start = start_spec_rpc(&env, "api", &script, &[], &[("DB_TOKEN", "DB.Token")]);
    assert_eq!(
        overlong_start["code"], "E_SECRET_DENIED",
        "{overlong_start}"
    );
    assert_eq!(approval(&env, &backend_id)["state"], "approved");
    assert!(!check_file.exists());

    // Restoring a valid value allows the still-unconsumed approval to succeed.
    write_private(&env, "values.env", format!("TOKEN={marker}\n").as_bytes());
    let recovered = start_config(&env, &config);
    assert_eq!(recovered.code, 0, "{}", recovered.all());
    assert_eq!(wait_for_file(&check_file).trim(), "ok");
    assert_eq!(approval(&env, &backend_id)["state"], "consumed");

    // (c) Registered app matched by @tag: succeeds while tag is present; fails closed after tag removal.
    write_policy(&env, &policy_for(&env, "[\"@prod\"]", 300));
    let reg_tagged = env.cli_raw(&[
        "start",
        "/bin/true",
        "--name",
        "tagged-api",
        "--tag",
        "prod",
        "--no-autorestart",
    ]);
    assert_eq!(reg_tagged.code, 0, "{}", reg_tagged.all());

    let tag_check = env.project().join("tag-check.txt");
    let tag_script = check_env_script(marker, &tag_check, false);
    let tagged_cfg = write_app_config(
        &env,
        "tagged.toml",
        "tagged-api",
        &tag_script,
        &["prod"],
        &[("DB_TOKEN", "DB.Token")],
    );
    let tag_ok_id = approved_app_grant(&env, "DB.Token", "tagged-api");
    let tag_ok = start_config(&env, &tagged_cfg);
    assert_eq!(tag_ok.code, 0, "{}", tag_ok.all());
    assert_eq!(wait_for_file(&tag_check).trim(), "ok");
    assert_eq!(approval(&env, &tag_ok_id)["state"], "consumed");

    // Request another approval while tagged, then launch with the tag removed.
    let tag_removed_id = approved_app_grant(&env, "DB.Token", "tagged-api");
    fs::remove_file(&tag_check).unwrap();
    let tag_removed = start_spec_rpc(
        &env,
        "tagged-api",
        &tag_script,
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );
    assert_eq!(tag_removed["code"], "E_SECRET_DENIED", "{tag_removed}");
    assert_eq!(approval(&env, &tag_removed_id)["state"], "approved");
    assert!(!tag_check.exists());
}

#[test]
fn pre_registration_first_launch_and_restart_with_fresh_approval() {
    let v1 = "MODEB-PREREG-VALUE-V1-6006";
    let v2 = "MODEB-PREREG-VALUE-V2-6007";
    let Some(env) = setup(v1, "[\"api\"]") else {
        return;
    };

    // App is not registered yet; pre-registration request succeeds via explicit name rule.
    assert!(env.app("api").is_none());
    let first_id = approved_app_grant(&env, "DB.Token", "api");
    assert!(uses(&env)["batches"][0]["target"]["id"].is_null());

    let out_file = env.project().join("value-hash.txt");
    let tmp_file = format!("{}.tmp", out_file.display());
    let script = format!(
        "printf '%s' \"${{DB_TOKEN:-}}\" | sha256sum | cut -d' ' -f1 > '{tmp_file}'; mv '{tmp_file}' '{}'; exec sleep 60",
        out_file.display()
    );
    let config = write_app_config(
        &env,
        "prereg.toml",
        "api",
        &script,
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );

    let first_start = start_config(&env, &config);
    assert_eq!(first_start.code, 0, "{}", first_start.all());
    assert_eq!(wait_for_file(&out_file).trim(), digest_hex(v1.as_bytes()));
    assert_eq!(approval(&env, &first_id)["state"], "consumed");

    let app_id = env.app("api").unwrap()["spec"]["id"].as_u64().unwrap();
    assert!(app_id > 0);

    // Update envfile to v2, request again (now bound to registered app_id), approve, and restart.
    write_private(&env, "values.env", format!("TOKEN={v2}\n").as_bytes());
    let second_id = approved_app_grant(&env, "DB.Token", "api");
    assert_eq!(uses(&env)["batches"][0]["target"]["id"], json!(app_id));

    fs::remove_file(&out_file).unwrap();
    let restarted = env.cli_raw(&["restart", "api"]);
    assert_eq!(restarted.code, 0, "{}", restarted.all());
    assert_eq!(wait_for_file(&out_file).trim(), digest_hex(v2.as_bytes()));
    assert_eq!(approval(&env, &second_id)["state"], "consumed");
}

#[test]
fn ambiguous_multiple_approved_batches_fails_closed_without_consuming() {
    let marker = "MODEB-AMBIGUOUS-MARKER-7008";
    let Some(env) = setup(marker, "[\"api\"]") else {
        return;
    };

    let first_id = approved_app_grant(&env, "DB.Token", "api");
    let second_id = approved_app_grant(&env, "DB.Token", "api");
    assert_ne!(first_id, second_id);

    let ran_file = env.project().join("ran.txt");
    let start = start_spec_rpc(
        &env,
        "api",
        &format!("echo ran > '{}'", ran_file.display()),
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );
    assert_eq!(start["code"], "E_SECRET_DENIED", "{start}");
    assert!(!ran_file.exists());
    assert_eq!(approval(&env, &first_id)["state"], "approved");
    assert_eq!(approval(&env, &second_id)["state"], "approved");
    assert!(notes(&env).contains(&"provider denied (ambiguous): DB.Token for api".to_owned()));
}

#[test]
fn ai_actor_cannot_start_or_restart_secret_env_app_or_invoke_secrets() {
    let marker = "MODEB-AI-REFUSED-MARKER-8009";
    let Some(env) = setup(marker, "[\"api\"]") else {
        return;
    };
    let check_file = env.project().join("ai-check.txt");
    let script = check_env_script(marker, &check_file, true);
    let config = write_app_config(
        &env,
        "ai-secret.toml",
        "api",
        &script,
        &[],
        &[("DB_TOKEN", "DB.Token")],
    );

    // 1. Even with an approved grant ready, AI actor cannot start an app with secret_env.
    let id = approved_app_grant(&env, "DB.Token", "api");
    let ai_cli_start = cli_as_ai(&env, &["start", config.to_str().unwrap()]);
    assert_ne!(ai_cli_start.code, 0, "{}", ai_cli_start.all());
    let ai_sock_start = agent_rpc(
        &env,
        json!({
            "type": "start",
            "spec": make_spec(&env, "api", &script, &[], &[("DB_TOKEN", "DB.Token")]),
        }),
    );
    assert_eq!(ai_sock_start["code"], "E_POLICY_DENIED", "{ai_sock_start}");
    assert_eq!(approval(&env, &id)["state"], "approved");
    assert!(!check_file.exists());

    // Human start consumes the grant cleanly.
    let human_start = start_config(&env, &config);
    assert_eq!(human_start.code, 0, "{}", human_start.all());
    assert_eq!(wait_for_file(&check_file).trim(), "ok");
    assert_eq!(approval(&env, &id)["state"], "consumed");

    // 2. With a fresh approved grant ready, AI actor cannot restart an app with secret_env.
    let restart_id = approved_app_grant(&env, "DB.Token", "api");
    fs::remove_file(&check_file).unwrap();
    let ai_cli_restart = cli_as_ai(&env, &["restart", "api"]);
    assert_ne!(ai_cli_restart.code, 0, "{}", ai_cli_restart.all());
    let ai_sock_restart = agent_rpc(
        &env,
        json!({
            "type": "restart",
            "selector": { "by": "name", "value": "api" },
        }),
    );
    assert_eq!(
        ai_sock_restart["code"], "E_POLICY_DENIED",
        "{ai_sock_restart}"
    );
    assert_eq!(approval(&env, &restart_id)["state"], "approved");
    assert!(!check_file.exists());

    // 3. AI actor cannot invoke any secrets verb (over CLI or agent.sock).
    let ai_cli_secrets = cli_as_ai(&env, &[NAME, "status"]);
    assert_ne!(ai_cli_secrets.code, 0, "{}", ai_cli_secrets.all());
    let ai_sock_secrets = agent_rpc(
        &env,
        json!({
            "type": "adapter",
            "op": "invoke",
            "verb": NAME,
            "cwd": env.project(),
            "argv": ["status"],
        }),
    );
    assert_eq!(
        ai_sock_secrets["code"], "E_POLICY_DENIED",
        "{ai_sock_secrets}"
    );

    // Ensure no provider call happened during AI denials (approval is still untouched and unused).
    assert_eq!(approval(&env, &restart_id)["state"], "approved");
    refused(invoke(&env, &["use", "invalid"]), "unknown_grant");
}
