mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use oxidepm_adapter_kit::state::StateDir;
use oxidepm_runtime_testkit::{core_bins, Env, Run};
use serde_json::{json, Value};
use support::{approve, enabled, successful, NAME};

fn setup_config(env: &Env) {
    let state_path = env.adapter_state_dir(NAME);
    let state = StateDir::open(&state_path).unwrap();
    state
        .write_private("commands.json", br#"{"grantee":"operator","commands":[]}"#)
        .unwrap();
}

fn invoke(env: &Env, options: &[&str], argv: &[&str]) -> Run {
    let mut args = vec!["--json"];
    args.extend_from_slice(options);
    args.push(NAME);
    args.extend_from_slice(argv);
    env.cli_raw(&args)
}

fn refuses_adapter(run: Run, expected_code: &str) {
    assert_ne!(run.code, 0, "{}", run.all());
    let parsed: Value = serde_json::from_str(&run.stdout).unwrap_or_else(|err| {
        panic!("expected json error output ({err}): {}", run.all());
    });
    assert_eq!(parsed["result"]["code"], expected_code, "{}", run.all());
}

fn agent_rpc_as(env: &Env, actor: &str, request: Value) -> Value {
    let mut socket = UnixStream::connect(env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let envelope = json!({
        "protocol": 2,
        "request_id": "privilege-rules",
        "actor": actor,
        "request": request,
    });
    writeln!(socket, "{envelope}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    serde_json::from_str::<Value>(&line).unwrap()["response"].clone()
}

fn agent_rpc(env: &Env, request: Value) -> Value {
    agent_rpc_as(env, "ai:demo", request)
}

fn proposal_payload(
    program: &str,
    args: &[&str],
    runas: &str,
    reason: &str,
    ttl_hours: u32,
) -> Value {
    json!({
        "program": program,
        "args": args,
        "runas": runas,
        "reason": reason,
        "ttl_hours": ttl_hours,
    })
}

fn submit_request(env: &Env, handler: &str, subject: &str, purpose: &str, payload: &str) -> Value {
    agent_rpc(
        env,
        json!({
            "type": "approval.request",
            "kind": "privilege.proposal",
            "handler": handler,
            "subject": subject,
            "purpose": purpose,
            "payload": payload,
        }),
    )
}

fn file_proposal(
    env: &Env,
    program: &str,
    args: &[&str],
    runas: &str,
    reason: &str,
    ttl_hours: u32,
) -> String {
    let payload = proposal_payload(program, args, runas, reason, ttl_hours);
    let subject = format!("{program} as {runas}");
    let response = submit_request(env, NAME, &subject, reason, &payload.to_string());
    assert_eq!(response["type"], "approval", "{response}");
    response["approval"]["id"].as_str().unwrap().to_owned()
}

fn approval_state(env: &Env, id: &str) -> Value {
    env.rpc(json!({"type": "approval.show", "id": id}))["approval"]["state"].clone()
}

#[test]
fn agent_proposal_appears_in_inbox_and_previews_cleanly() {
    let env = enabled();
    setup_config(&env);
    let state_path = env.adapter_state_dir(NAME);

    let id = file_proposal(
        &env,
        "/opt/fixture/report",
        &["status"],
        "root",
        "Read report status",
        24,
    );
    let dirty_id = file_proposal(
        &env,
        "/opt/fixture/report",
        &["status"],
        "root",
        "Check\x1b\n\u{202e} status",
        24,
    );
    let dirty_arg_id = file_proposal(
        &env,
        "/opt/fixture/report",
        &["status\x1b\n\u{202e}"],
        "root",
        "Check dirty arg",
        12,
    );

    let listed = successful(invoke(&env, &[], &["inbox"]));
    assert_eq!(listed["proposals"].as_array().unwrap().len(), 3);
    let entry = listed["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id)
        .unwrap();
    assert_eq!(entry["state"], "pending");
    assert_eq!(entry["subject"], "/opt/fixture/report as root");
    assert_eq!(entry["purpose"], "Read report status");
    assert_eq!(entry["args"], json!(["status"]));
    assert_eq!(entry["ttl_hours"], 24);
    assert_eq!(entry["requester"], "ai:demo");
    assert!(entry["expires_at"].is_string());

    let dry_listed = successful(invoke(&env, &["--dry-run"], &["inbox", "--offset", "0"]));
    assert_eq!(dry_listed["proposals"], listed["proposals"]);

    for options in [&[][..], &["--dry-run"][..]] {
        let preview = successful(invoke(&env, options, &["inbox", "show", &id]));
        assert_eq!(preview["id"], id);
        assert_eq!(preview["state"], "pending");
        assert_eq!(preview["requester"], "ai:demo");
        assert!(preview["expires_at"].is_string());
        assert_eq!(preview["program"], "/opt/fixture/report");
        assert_eq!(preview["args"], json!(["status"]));
        assert_eq!(preview["runas"], "root");
        assert_eq!(preview["reason"], "Read report status");
        assert_eq!(preview["ttl_hours"], 24);
        assert_eq!(preview["allowed"], true);
        assert!(preview["refusal"].is_null());
    }

    // Control/bidi characters in payload reason cannot match the daemon-sanitized approval purpose.
    refuses_adapter(
        invoke(&env, &["--dry-run"], &["inbox", "show", &dirty_id]),
        "invalid_proposal",
    );

    let dirty_arg_preview = successful(invoke(
        &env,
        &["--dry-run"],
        &["inbox", "show", &dirty_arg_id],
    ));
    assert_eq!(dirty_arg_preview["args"], json!(["status"]));
    assert_eq!(dirty_arg_preview["allowed"], false);
    assert!(dirty_arg_preview["refusal"].is_string());

    assert!(!state_path.join("rules.json").exists());
}

#[test]
fn pending_agent_proposal_cannot_be_accepted() {
    let env = enabled();
    setup_config(&env);
    let state_path = env.adapter_state_dir(NAME);

    let id = file_proposal(
        &env,
        "/opt/fixture/report",
        &["status"],
        "root",
        "Read report status",
        24,
    );

    refuses_adapter(
        invoke(&env, &[], &["accept", &id, "--tag", "ops"]),
        "approval_required",
    );
    assert_eq!(approval_state(&env, &id), "pending");
    assert!(!state_path.join("rules.json").exists());
}

#[test]
fn approved_agent_proposal_adopts_into_draft_and_flows_through_generate_request_check() {
    let env = enabled();
    setup_config(&env);
    let state_path = env.adapter_state_dir(NAME);

    let id = file_proposal(
        &env,
        "/opt/fixture/report",
        &["status"],
        "root",
        "Read report status",
        24,
    );
    approve(&env, &id);

    refuses_adapter(
        invoke(&env, &["--dry-run"], &["accept", &id, "--tag", "ops"]),
        "live_required",
    );
    assert_eq!(approval_state(&env, &id), "approved");
    assert!(!state_path.join("rules.json").exists());

    let accepted = successful(invoke(&env, &[], &["accept", &id, "--tag", "ops"]));
    let rule_id = accepted["id"].as_str().unwrap();
    assert!(rule_id.starts_with("APPROVAL_"), "{accepted}");
    assert_eq!(accepted["tag"], "ops");
    assert_eq!(accepted["approval_id"], id);
    assert_eq!(accepted["requester"], "ai:demo");
    assert_eq!(accepted["decider"], "human:cli");
    assert_eq!(approval_state(&env, &id), "consumed");
    assert!(state_path.join("rules.json").is_file());

    refuses_adapter(
        invoke(&env, &[], &["accept", &id, "--tag", "ops"]),
        "approval_required",
    );

    let generated = successful(invoke(&env, &[], &["generate"]));
    assert_eq!(generated["rules"], 1);
    let requested = successful(invoke(&env, &[], &["request"]));
    assert_eq!(requested["sha256"], generated["sha256"]);
    let rule_approval_id = requested["id"].as_str().unwrap();
    approve(&env, rule_approval_id);

    let checked = successful(invoke(&env, &[], &["check", rule_approval_id]));
    assert_eq!(checked["sha256"], requested["sha256"]);
    assert_eq!(checked["validation"], "checked");
    let checked_bytes = fs::read_to_string(checked["path"].as_str().unwrap()).unwrap();
    assert!(checked_bytes
        .contains("operator ALL=(root) NOPASSWD: NOEXEC: /opt/fixture/report status\n"));

    let duplicate_id = file_proposal(
        &env,
        "/opt/fixture/report",
        &["status"],
        "root",
        "Duplicate report request",
        24,
    );
    let duplicate_preview = successful(invoke(&env, &[], &["inbox", "show", &duplicate_id]));
    assert_eq!(duplicate_preview["allowed"], false);
    assert!(duplicate_preview["refusal"].is_string());
    approve(&env, &duplicate_id);
    refuses_adapter(
        invoke(&env, &[], &["accept", &duplicate_id, "--tag", "ops"]),
        "existing_entry",
    );
    assert_eq!(approval_state(&env, &duplicate_id), "approved");
}

#[test]
fn denied_program_or_bad_shape_refused_before_consume() {
    let env = enabled();
    setup_config(&env);
    let state_path = env.adapter_state_dir(NAME);

    let cases: &[(&str, &[&str], &str, u32)] = &[
        ("/usr/bin/bash", &["-c"], "root", 24),
        ("/usr/bin/vim", &["status"], "root", 24),
        ("/usr/bin/python3", &["status"], "root", 24),
        ("/opt/fixture/report", &["*"], "root", 24),
        ("/opt/fixture/report", &["../other"], "root", 24),
        ("/opt/fixture/report", &[], "root", 24),
        ("/opt/fixture/report", &["status"], "operator", 24),
        ("/opt/fixture/report", &["status"], "root", 0),
        ("/opt/fixture/report", &["status"], "root", 721),
    ];

    for (program, args, runas, ttl_hours) in cases {
        let id = file_proposal(&env, program, args, runas, "Invalid request", *ttl_hours);
        let preview = successful(invoke(&env, &[], &["inbox", "show", &id]));
        assert_eq!(
            preview["allowed"], false,
            "case ({program}, {args:?}, {runas}, {ttl_hours}): {preview}"
        );
        assert!(
            preview["refusal"].as_str().is_some_and(|s| !s.is_empty()),
            "case ({program}, {args:?}, {runas}, {ttl_hours}): {preview}"
        );

        approve(&env, &id);
        let run = invoke(&env, &[], &["accept", &id, "--tag", "ops"]);
        assert_ne!(
            run.code,
            0,
            "case ({program}, {args:?}, {runas}, {ttl_hours}) should fail: {}",
            run.all()
        );
        assert_eq!(
            approval_state(&env, &id),
            "approved",
            "case ({program}, {args:?}, {runas}, {ttl_hours}) must stay unconsumed"
        );
        assert!(!state_path.join("rules.json").exists());
    }
}

#[test]
fn invalid_payload_subject_unknown_field_or_oversized_refused() {
    let env = enabled();
    setup_config(&env);
    let state_path = env.adapter_state_dir(NAME);

    let oversized = " ".repeat(1025);
    let oversized_resp = submit_request(
        &env,
        NAME,
        "/opt/fixture/report as root",
        "Reason",
        &oversized,
    );
    assert_eq!(oversized_resp["type"], "error", "{oversized_resp}");

    let mut unknown = proposal_payload("/opt/fixture/report", &["status"], "root", "Reason", 24);
    unknown["extra"] = json!(true);
    let unknown_resp = submit_request(
        &env,
        NAME,
        "/opt/fixture/report as root",
        "Reason",
        &unknown.to_string(),
    );
    let unknown_id = unknown_resp["approval"]["id"].as_str().unwrap().to_owned();
    refuses_adapter(
        invoke(&env, &[], &["inbox", "show", &unknown_id]),
        "invalid_proposal",
    );
    approve(&env, &unknown_id);
    refuses_adapter(
        invoke(&env, &[], &["accept", &unknown_id, "--tag", "ops"]),
        "invalid_proposal",
    );
    assert_eq!(approval_state(&env, &unknown_id), "approved");

    let valid_payload = proposal_payload("/opt/fixture/report", &["status"], "root", "Reason", 24);
    let mismatched_resp = submit_request(
        &env,
        NAME,
        "/opt/fixture/other as root",
        "Reason",
        &valid_payload.to_string(),
    );
    let mismatched_id = mismatched_resp["approval"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    refuses_adapter(
        invoke(&env, &[], &["inbox", "show", &mismatched_id]),
        "invalid_proposal",
    );
    approve(&env, &mismatched_id);
    refuses_adapter(
        invoke(&env, &[], &["accept", &mismatched_id, "--tag", "ops"]),
        "invalid_proposal",
    );
    assert_eq!(approval_state(&env, &mismatched_id), "approved");

    let wrong_purpose_resp = submit_request(
        &env,
        NAME,
        "/opt/fixture/report as root",
        "Different approval purpose",
        &valid_payload.to_string(),
    );
    let wrong_purpose_id = wrong_purpose_resp["approval"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    refuses_adapter(
        invoke(&env, &[], &["inbox", "show", &wrong_purpose_id]),
        "invalid_proposal",
    );
    approve(&env, &wrong_purpose_id);
    refuses_adapter(
        invoke(&env, &[], &["accept", &wrong_purpose_id, "--tag", "ops"]),
        "invalid_proposal",
    );
    assert_eq!(approval_state(&env, &wrong_purpose_id), "approved");
    assert!(!state_path.join("rules.json").exists());
}

#[test]
fn agent_cannot_invoke_inbox_or_accept_or_self_consume() {
    let env = enabled();
    setup_config(&env);
    let state_path = env.adapter_state_dir(NAME);

    let payload = proposal_payload("/opt/fixture/report", &["status"], "root", "Reason", 24);
    let subject = "/opt/fixture/report as root";
    let resp = submit_request(&env, NAME, subject, "Reason", &payload.to_string());
    let id = resp["approval"]["id"].as_str().unwrap().to_owned();
    let digest = resp["approval"]["subject_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    approve(&env, &id);

    for argv in [
        vec!["inbox"],
        vec!["inbox", "show", &id],
        vec!["accept", &id, "--tag", "ops"],
    ] {
        let mut cli_args = vec!["--json", NAME];
        cli_args.extend(argv.iter().copied());
        let cli = Command::new(&core_bins().cli)
            .args(&cli_args)
            .env("HOME", &env.home)
            .env("OXIDEPM_HOME", &env.home)
            .env("OXIDEPM_ACTOR", "ai:demo")
            .current_dir(env.project())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!cli.status.success(), "{argv:?}");
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&cli.stdout),
            String::from_utf8_lossy(&cli.stderr)
        );
        assert!(combined.contains("E_POLICY_DENIED"), "{argv:?}: {combined}");

        let via_agent = agent_rpc_as(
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
        assert_eq!(via_agent["code"], "E_POLICY_DENIED", "{via_agent}");
    }

    let self_consume = agent_rpc(
        &env,
        json!({
            "type": "approval.consume",
            "id": id,
            "kind": "privilege.proposal",
            "subject": subject,
            "subject_sha256": digest,
        }),
    );
    assert_eq!(
        self_consume["code"], "E_APPROVAL_NOT_FOUND",
        "{self_consume}"
    );
    assert_eq!(approval_state(&env, &id), "approved");
    assert!(!state_path.join("rules.json").exists());
}

#[test]
fn proposals_for_other_handlers_or_main_socket_are_invisible() {
    let env = enabled();
    setup_config(&env);
    let state_path = env.adapter_state_dir(NAME);

    let payload = proposal_payload("/opt/fixture/report", &["status"], "root", "Reason", 24);
    let subject = "/opt/fixture/report as root";

    let other_resp = submit_request(&env, "other", subject, "Reason", &payload.to_string());
    assert_eq!(other_resp["type"], "approval", "{other_resp}");
    let other_id = other_resp["approval"]["id"].as_str().unwrap().to_owned();

    let main_resp = env.rpc(json!({
        "type": "approval.request",
        "kind": "privilege.proposal",
        "handler": NAME,
        "subject": subject,
        "purpose": "Filed on main socket",
        "payload": payload.to_string(),
    }));
    assert_eq!(main_resp["type"], "approval", "{main_resp}");
    let main_id = main_resp["approval"]["id"].as_str().unwrap().to_owned();

    let own_id = file_proposal(
        &env,
        "/opt/fixture/report",
        &["status"],
        "root",
        "Agent request",
        24,
    );

    let listed = successful(invoke(&env, &[], &["inbox"]));
    assert_eq!(listed["proposals"].as_array().unwrap().len(), 1);
    assert_eq!(listed["proposals"][0]["id"], own_id);

    approve(&env, &other_id);
    approve(&env, &main_id);

    for hidden_id in [&other_id, &main_id] {
        let show = invoke(&env, &[], &["inbox", "show", hidden_id]);
        assert_ne!(show.code, 0, "{hidden_id}: {}", show.all());
        let accept = invoke(&env, &[], &["accept", hidden_id, "--tag", "ops"]);
        assert_ne!(accept.code, 0, "{hidden_id}: {}", accept.all());
        assert_eq!(approval_state(&env, hidden_id), "approved");
    }
    assert!(!state_path.join("rules.json").exists());
}
