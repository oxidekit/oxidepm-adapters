//! Agent-filed approval requests addressed to the secrets adapter.

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use oxidepm_runtime_testkit::{core_bins, wait_for, Env, Run};
use serde_json::{json, Value};
use support::{
    approval, approve, invoke, program, refused, result, uses, write_policy, write_private, NAME,
};

const PURPOSE: &str = "Run fixture command";
const APP_PURPOSE: &str = "Read build metadata";
const PRINT_STDIN_HEX: &str = r#"IFS= read -r -d '' v; for ((i = 0; i < ${#v}; i++)); do printf '%02x' "'${v:i:1}"; done; echo"#;

fn hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

fn bash(script: &str) -> Vec<String> {
    vec![program("bash"), "-c".into(), script.into()]
}

fn policy_with_exec(env: &Env, run_exec: Option<&[String]>) -> String {
    let state = env.adapter_state_dir(NAME);
    let exec_line = match run_exec {
        Some(argv) => format!("exec = {}\n", serde_json::to_string(argv).unwrap()),
        None => String::new(),
    };
    format!(
        concat!(
            "[secret.Run]\n",
            "backend = \"envfile\"\n",
            "key = \"{state}/values.env#TOKEN\"\n",
            "purpose = \"{purpose}\"\n",
            "apps = [\"unused-app\"]\n",
            "{exec_line}",
            "ttl_secs = 90\n",
            "\n",
            "[secret.Build]\n",
            "backend = \"envfile\"\n",
            "key = \"{state}/values.env#TOKEN\"\n",
            "purpose = \"{app_purpose}\"\n",
            "apps = [\"@Build\"]\n",
            "ttl_secs = 90\n",
        ),
        state = state.display(),
        purpose = PURPOSE,
        app_purpose = APP_PURPOSE,
        exec_line = exec_line,
    )
}

fn setup(value: &str, argv: &[String]) -> Option<Env> {
    let env = support::service()?;
    write_private(&env, "values.env", format!("TOKEN={value}\n").as_bytes());
    write_policy(&env, &policy_with_exec(&env, Some(argv)));
    Some(env)
}

fn agent_rpc_as(env: &Env, actor: &str, request: Value) -> Value {
    let mut socket = UnixStream::connect(env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let envelope = json!({
        "protocol": 2,
        "request_id": "secrets-agent-inbox",
        "actor": actor,
        "request": request,
    });
    writeln!(socket, "{envelope}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    serde_json::from_str::<Value>(&line).unwrap()["response"].clone()
}

fn agent_request(env: &Env, handler: &str, subject: &str, purpose: &str, payload: &str) -> Value {
    agent_rpc_as(
        env,
        "ai:demo",
        json!({
            "type": "approval.request",
            "kind": "secrets.agent_request",
            "handler": handler,
            "subject": subject,
            "purpose": purpose,
            "payload": payload,
        }),
    )
}

fn approval_id(response: &Value) -> String {
    assert_eq!(response["type"], "approval", "{response}");
    response["approval"]["id"].as_str().unwrap().to_owned()
}

fn run_payload(name: &str, purpose: &str) -> String {
    json!({
        "name": name,
        "purpose": purpose,
        "mode": "run",
    })
    .to_string()
}

fn app_payload(name: &str, purpose: &str, app: &str) -> String {
    json!({
        "name": name,
        "purpose": purpose,
        "mode": "app",
        "app": app,
    })
    .to_string()
}

fn invoke_dry_run(env: &Env, args: &[&str]) -> Run {
    let mut command = vec!["--json", "--dry-run", NAME];
    command.extend_from_slice(args);
    env.cli_raw(&command)
}

fn accept_shown(env: &Env, id: &str) -> (Run, Value) {
    let run = env.cli_raw(&[NAME, "accept", id]);
    let last = run
        .stdout
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or_default();
    let value = serde_json::from_str(last).unwrap_or_else(|_| panic!("{}", run.all()));
    (run, value)
}

fn notes(env: &Env) -> Vec<String> {
    uses(env)["audit"]
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn agent_request_appears_in_inbox_and_previews_against_policy() {
    let value = "inbox-preview-value-marker";
    let Some(env) = setup(value, &bash(PRINT_STDIN_HEX)) else {
        return;
    };
    // Remove the envfile to confirm preview never reads secret source files.
    fs::remove_file(env.adapter_state_dir(NAME).join("values.env")).unwrap();

    let created = agent_request(
        &env,
        "secrets",
        "Run for run",
        PURPOSE,
        &run_payload("Run", PURPOSE),
    );
    let id = approval_id(&created);
    let expires_at = created["approval"]["expires_at"].clone();

    for listed in [
        result(invoke(&env, &["inbox"])),
        result(invoke(&env, &["inbox", "--offset", "0"])),
        result(invoke_dry_run(&env, &["inbox"])),
    ] {
        assert_eq!(
            listed["requests"],
            json!([{
                "id": id,
                "state": "pending",
                "subject": "Run for run",
                "requester": "ai:demo",
                "expires_at": expires_at,
            }])
        );
        assert!(listed["next_offset"].is_null());
        assert!(!listed.to_string().contains(value));
    }

    for preview in [
        result(invoke(&env, &["inbox", "show", &id])),
        result(invoke_dry_run(&env, &["inbox", "show", &id])),
    ] {
        assert_eq!(
            preview,
            json!({
                "id": id,
                "state": "pending",
                "requester": "ai:demo",
                "expires_at": expires_at,
                "name": "Run",
                "mode": "run",
                "target": "run",
                "purpose": PURPOSE,
                "policy_allowed": true,
                "refusal": null,
                "next": [
                    format!("oxidepm approvals approve {id}"),
                    format!("oxidepm secrets accept {id}"),
                ],
            })
        );
        assert!(!preview.to_string().contains(value));
    }

    approve(&env, &id);
    let approved_preview = result(invoke(&env, &["inbox", "show", &id]));
    assert_eq!(approved_preview["state"], "approved");
    assert_eq!(approved_preview["policy_allowed"], true);
    assert_eq!(
        approved_preview["next"],
        json!([format!("oxidepm secrets accept {id}")])
    );
    assert_eq!(approval(&env, &id)["state"], "approved");
}

#[test]
fn pending_agent_request_cannot_be_accepted() {
    let value = "pending-agent-value-marker";
    let Some(env) = setup(value, &bash("echo ran > ../../ran-marker")) else {
        return;
    };
    let id = approval_id(&agent_request(
        &env,
        "secrets",
        "Run for run",
        PURPOSE,
        &run_payload("Run", PURPOSE),
    ));

    refused(invoke(&env, &["accept", &id]), "not_approved");
    assert_eq!(approval(&env, &id)["state"], "pending");
    assert!(!env.adapter_state_dir(NAME).join("ran-marker").exists());
    assert!(!env.adapter_state_dir(NAME).join("run").exists());
    let log = notes(&env);
    assert!(log.contains(&format!("agent accept refused (approval {id})")));
    assert!(!uses(&env).to_string().contains(value));
}

#[test]
fn approved_agent_run_request_delivers_secret_to_confined_command_once() {
    let value = "agent-run-secret-marker";
    let Some(env) = setup(value, &bash(PRINT_STDIN_HEX)) else {
        return;
    };
    let id = approval_id(&agent_request(
        &env,
        "secrets",
        "Run for run",
        PURPOSE,
        &run_payload("Run", PURPOSE),
    ));
    approve(&env, &id);

    refused(invoke_dry_run(&env, &["accept", &id]), "live_required");
    assert_eq!(approval(&env, &id)["state"], "approved");

    let (run, mut accepted) = accept_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(lines[0], hex(value), "{}", run.all());
    assert!(accepted["duration_ms"].is_u64(), "{accepted}");
    accepted.as_object_mut().unwrap().remove("duration_ms");
    assert_eq!(
        accepted,
        json!({
            "id": id,
            "name": "Run",
            "target": "run",
            "requester": "ai:demo",
            "decider": "human:cli",
            "state": "consumed",
            "exit_code": 0,
            "signal": null,
            "timed_out": false,
            "output_bytes": (lines[0].len() + 1) as u64,
            "truncated": false,
        })
    );
    assert_eq!(approval(&env, &id)["state"], "consumed");
    assert!(!env.adapter_state_dir(NAME).join("run").exists());

    // Second accept must be refused because the approval is already consumed.
    refused(invoke(&env, &["accept", &id]), "not_approved");

    let log = notes(&env);
    assert!(log.contains(&format!(
        "accepted agent request Run for run by ai:demo (approval {id})"
    )));
    assert!(log.contains(&format!("ran Run (approval {id}): exit code 0")));

    // Secret value must be absent from stdout, stderr, JSON, uses.json, audit, and adapter logs.
    let audit_dir = env.home.join("audit");
    assert!(wait_for(5, || {
        fs::read_to_string(audit_dir.join("audit.jsonl"))
            .unwrap()
            .contains("Adapter reported a note")
    }));
    let mut artifacts = vec![
        run.all(),
        accepted.to_string(),
        uses(&env).to_string(),
        approval(&env, &id).to_string(),
        env.daemon_stderr(),
    ];
    for entry in fs::read_dir(&audit_dir).unwrap() {
        artifacts.push(fs::read_to_string(entry.unwrap().path()).unwrap());
    }
    for text in artifacts {
        assert!(
            !text.contains(value),
            "secret marker leaked into output or logs"
        );
    }
}

#[test]
fn approved_agent_app_request_consumes_accounting_without_value() {
    let value = "agent-app-secret-marker";
    let Some(env) = setup(value, &bash(PRINT_STDIN_HEX)) else {
        return;
    };
    let start = env.cli_raw(&[
        "start",
        "/bin/true",
        "--name",
        "build-job",
        "--tag",
        "Build",
        "--no-autorestart",
    ]);
    assert_eq!(start.code, 0, "{}", start.all());

    let id = approval_id(&agent_request(
        &env,
        "secrets",
        "Build for build-job",
        APP_PURPOSE,
        &app_payload("Build", APP_PURPOSE, "build-job"),
    ));
    let preview = result(invoke(&env, &["inbox", "show", &id]));
    assert_eq!(preview["mode"], "app");
    assert_eq!(preview["target"], "build-job");
    assert_eq!(preview["policy_allowed"], true);
    assert!(preview["refusal"].is_null());

    approve(&env, &id);
    let run = invoke(&env, &["accept", &id]);
    let accepted = result(run);
    assert_eq!(
        accepted,
        json!({
            "id": id,
            "name": "Build",
            "target": "build-job",
            "requester": "ai:demo",
            "decider": "human:cli",
            "state": "consumed",
        })
    );
    assert!(!accepted.to_string().contains(value));
    assert_eq!(approval(&env, &id)["state"], "consumed");
    assert!(notes(&env).contains(&format!(
        "accepted agent request Build for build-job by ai:demo (approval {id})"
    )));
    refused(invoke(&env, &["accept", &id]), "not_approved");
}

#[test]
fn policy_denial_fails_before_consume() {
    let value = "policy-deny-value-marker";
    let Some(env) = setup(value, &bash(PRINT_STDIN_HEX)) else {
        return;
    };

    // Unknown secret, wrong purpose, and disallowed app.
    let cases = [
        (
            "Unknown for run",
            PURPOSE,
            run_payload("Unknown", PURPOSE),
            "denied",
        ),
        (
            "Run for run",
            "Wrong purpose",
            run_payload("Run", "Wrong purpose"),
            "denied",
        ),
        (
            "Build for other-app",
            APP_PURPOSE,
            app_payload("Build", APP_PURPOSE, "other-app"),
            "denied",
        ),
    ];

    for (subject, purpose, payload, code) in cases {
        let id = approval_id(&agent_request(&env, "secrets", subject, purpose, &payload));
        let preview = result(invoke(&env, &["inbox", "show", &id]));
        assert_eq!(preview["policy_allowed"], false, "{preview}");
        assert!(preview["refusal"].is_string(), "{preview}");
        assert_eq!(preview["next"], json!([]), "{preview}");

        approve(&env, &id);
        refused(invoke(&env, &["accept", &id]), code);
        assert_eq!(approval(&env, &id)["state"], "approved");
    }

    // Missing exec in policy.
    write_policy(&env, &policy_with_exec(&env, None));
    let missing_exec_id = approval_id(&agent_request(
        &env,
        "secrets",
        "Run for run",
        PURPOSE,
        &run_payload("Run", PURPOSE),
    ));
    let preview = result(invoke(&env, &["inbox", "show", &missing_exec_id]));
    assert_eq!(preview["policy_allowed"], false, "{preview}");
    assert!(preview["refusal"].is_string(), "{preview}");
    approve(&env, &missing_exec_id);
    refused(invoke(&env, &["accept", &missing_exec_id]), "denied");
    assert_eq!(approval(&env, &missing_exec_id)["state"], "approved");

    // Unrunnable exec (missing binary path).
    let missing_bin = vec!["/usr/bin/oxidepm-fixture-missing-program".to_owned()];
    write_policy(&env, &policy_with_exec(&env, Some(&missing_bin)));
    let preview = result(invoke(&env, &["inbox", "show", &missing_exec_id]));
    assert_eq!(preview["policy_allowed"], false, "{preview}");
    assert!(preview["refusal"].is_string(), "{preview}");
    refused(invoke(&env, &["accept", &missing_exec_id]), "exec_refused");
    assert_eq!(approval(&env, &missing_exec_id)["state"], "approved");

    // Backend read failure (missing envfile) fails before consume.
    write_policy(&env, &policy_with_exec(&env, Some(&bash(PRINT_STDIN_HEX))));
    fs::remove_file(env.adapter_state_dir(NAME).join("values.env")).unwrap();
    refused(invoke(&env, &["accept", &missing_exec_id]), "file_missing");
    assert_eq!(approval(&env, &missing_exec_id)["state"], "approved");
}

#[test]
fn invalid_payload_digest_subject_or_rotate_is_refused() {
    let value = "invalid-payload-value-marker";
    let Some(env) = setup(value, &bash("echo ran > ../../ran-marker")) else {
        return;
    };

    // Oversized payload is refused by the daemon IPC limit.
    let oversized = " ".repeat(1025);
    let reply = agent_request(&env, "secrets", "Run for run", PURPOSE, &oversized);
    assert_eq!(reply["code"], "E_BAD_REQUEST", "{reply}");

    let marker = "untrusted-payload-marker-xyz";
    let bad_cases = [
        (
            "Run for run",
            PURPOSE,
            json!({
                "name": "Run",
                "purpose": PURPOSE,
                "mode": "run",
                "extra": marker,
            })
            .to_string(),
        ),
        (
            "Run for rotate",
            PURPOSE,
            json!({
                "name": "Run",
                "purpose": PURPOSE,
                "mode": "rotate",
            })
            .to_string(),
        ),
        (
            "Run for run",
            PURPOSE,
            json!({
                "name": "Run",
                "purpose": PURPOSE,
                "mode": "run",
                "exec": [program("true")],
            })
            .to_string(),
        ),
        (
            "Run for run",
            PURPOSE,
            json!({
                "name": "Run",
                "purpose": PURPOSE,
                "mode": "run",
                "count": 2,
            })
            .to_string(),
        ),
        ("Other for run", PURPOSE, run_payload("Run", PURPOSE)),
        (
            "Run for run",
            "Different approved purpose",
            run_payload("Run", PURPOSE),
        ),
    ];

    for (subject, purpose, payload) in bad_cases {
        let id = approval_id(&agent_request(&env, "secrets", subject, purpose, &payload));
        let show_run = invoke(&env, &["inbox", "show", &id]);
        assert!(!show_run.all().contains(marker));
        refused(show_run, "invalid_agent_request");

        approve(&env, &id);
        let accept_run = invoke(&env, &["accept", &id]);
        assert!(!accept_run.all().contains(marker));
        refused(accept_run, "invalid_agent_request");
        assert_eq!(approval(&env, &id)["state"], "approved");
    }

    assert!(!env.adapter_state_dir(NAME).join("ran-marker").exists());
    assert!(!uses(&env).to_string().contains(marker));
}

#[test]
fn agent_cannot_invoke_inbox_or_accept_or_self_consume() {
    let value = "agent-refused-value-marker";
    let Some(env) = setup(value, &bash(PRINT_STDIN_HEX)) else {
        return;
    };
    let payload = run_payload("Run", PURPOSE);
    let created = agent_request(&env, "secrets", "Run for run", PURPOSE, &payload);
    let id = approval_id(&created);
    let digest = created["approval"]["subject_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    approve(&env, &id);

    // OXIDEPM_ACTOR=ai:demo on CLI (daemon.sock) is refused for inbox, inbox show, and accept.
    for args in [
        vec!["secrets", "inbox"],
        vec!["secrets", "inbox", "show", &id],
        vec!["secrets", "accept", &id],
    ] {
        let output = Command::new(&core_bins().cli)
            .args(&args)
            .env("HOME", &env.home)
            .env("OXIDEPM_HOME", &env.home)
            .env("OXIDEPM_ACTOR", "ai:demo")
            .current_dir(env.project())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!output.status.success(), "{args:?}\n{stdout}\n{stderr}");
        assert!(
            stderr.contains("caution verb") || stderr.contains("E_POLICY_DENIED"),
            "{args:?}: {stderr}"
        );
        assert!(!stdout.contains(value));
    }

    // agent.sock claiming human:operator calling adapter invoke secrets ... is refused.
    for argv in [
        vec!["inbox"],
        vec!["inbox", "show", &id],
        vec!["accept", &id],
    ] {
        let reply = agent_rpc_as(
            &env,
            "human:operator",
            json!({
                "type": "adapter",
                "op": "invoke",
                "verb": NAME,
                "cwd": env.project(),
                "argv": argv,
            }),
        );
        assert_eq!(reply["code"], "E_POLICY_DENIED", "{reply}");
    }

    // agent.sock ai:demo cannot consume its own handler-addressed approval.
    let self_consume = agent_rpc_as(
        &env,
        "ai:demo",
        json!({
            "type": "approval.consume",
            "id": id,
            "kind": "secrets.agent_request",
            "subject": "Run for run",
            "subject_sha256": digest,
        }),
    );
    assert_eq!(
        self_consume["code"], "E_APPROVAL_NOT_FOUND",
        "{self_consume}"
    );
    assert_eq!(approval(&env, &id)["state"], "approved");
}

#[test]
fn requests_for_other_handlers_or_main_socket_are_invisible() {
    let value = "invisible-handler-value-marker";
    let Some(env) = setup(value, &bash(PRINT_STDIN_HEX)) else {
        return;
    };
    let payload = run_payload("Run", PURPOSE);

    // Addressed to another handler.
    let other_id = approval_id(&agent_request(
        &env,
        "other",
        "Run for run",
        PURPOSE,
        &payload,
    ));

    // Filed on daemon.sock (requester_via == "main") addressed to secrets.
    let main_reply = env.rpc(json!({
        "type": "approval.request",
        "kind": "secrets.agent_request",
        "handler": "secrets",
        "subject": "Run for run",
        "purpose": PURPOSE,
        "payload": payload,
    }));
    let main_id = approval_id(&main_reply);

    // Valid agent request on agent.sock addressed to secrets.
    let own_id = approval_id(&agent_request(
        &env,
        "secrets",
        "Run for run",
        PURPOSE,
        &payload,
    ));

    let listed = result(invoke(&env, &["inbox"]));
    let requests = listed["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1, "{listed}");
    assert_eq!(requests[0]["id"], own_id);

    for hidden in [&other_id, &main_id] {
        approve(&env, hidden);
        refused(invoke(&env, &["inbox", "show", hidden]), "unknown_grant");
        refused(invoke(&env, &["accept", hidden]), "unknown_grant");
        assert_eq!(approval(&env, hidden)["state"], "approved");
    }
}
