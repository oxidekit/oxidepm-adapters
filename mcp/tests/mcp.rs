#![forbid(unsafe_code)]

//! Real-daemon integration tests for the `oxidepm-mcp` stdio session adapter.

mod support;

use serde_json::{json, Value};

use support::{wait_for, Env};

const CANARY_SECRET: &str = "canary-value-987654321";

/// Run the full MCP session flow over real piped stdio for a given caller (`Some("ai:demo")`
/// or `None` for human), exercising tools, resources, redaction, proposals, and clean exit.
fn exercise_full_session(env: &Env, actor: Option<&str>, app_name: &str) {
    let mut mcp = env.spawn_mcp(actor);

    let init = mcp.initialize("2025-06-18");
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "oxidepm-mcp");

    // tools/list
    mcp.send_json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    let tools_resp = mcp.read_json();
    assert_eq!(tools_resp["result"]["tools"].as_array().unwrap().len(), 17);

    // resources/list & resources/templates/list
    mcp.send_json(&json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }));
    let res_list = mcp.read_json();
    assert_eq!(res_list["result"]["resources"].as_array().unwrap().len(), 4);

    mcp.send_json(&json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/templates/list" }));
    let tpl_list = mcp.read_json();
    assert_eq!(
        tpl_list["result"]["resourceTemplates"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 1. oxidepm_daemon_status
    let (ds, err) = mcp.call_tool(10, "oxidepm_daemon_status", json!({}));
    assert!(!err, "daemon_status error: {ds}");
    assert_eq!(ds["audit"], "ok");
    assert!(ds["sandbox"].is_object());

    // 2. oxidepm_status
    let (st, err) = mcp.call_tool(11, "oxidepm_status", json!({ "tag": "demo" }));
    assert!(!err, "status error: {st}");
    assert_eq!(st["count"], 1);
    assert_eq!(st["apps"][0]["name"], app_name);

    // 3. oxidepm_show (must redact SECRET_TOKEN)
    let (show, err) = mcp.call_tool(12, "oxidepm_show", json!({ "app": app_name }));
    assert!(!err, "show error: {show}");
    assert_eq!(show["app"]["spec"]["env"]["SECRET_TOKEN"], "<redacted>");
    assert!(
        !show.to_string().contains(CANARY_SECRET),
        "oxidepm_show leaked secret: {show}"
    );

    // 4. oxidepm_describe (must redact SECRET_TOKEN)
    let (desc, err) = mcp.call_tool(13, "oxidepm_describe", json!({ "app": app_name }));
    assert!(!err, "describe error: {desc}");
    assert_eq!(desc["env"]["SECRET_TOKEN"], "<redacted>");
    assert!(
        !desc.to_string().contains(CANARY_SECRET),
        "oxidepm_describe leaked secret: {desc}"
    );

    // 5. oxidepm_logs (daemon scrubs app env secret >= 6 bytes; never leaks canary)
    let (logs, err) = mcp.call_tool(
        14,
        "oxidepm_logs",
        json!({ "app": app_name, "lines": 50, "stream": "both" }),
    );
    assert!(!err, "logs error: {logs}");
    assert_eq!(logs["untrusted_app_logs"], true);
    assert_eq!(logs["scrubbed_by_daemon"], true);
    let log_blob = logs.to_string();
    assert!(
        !log_blob.contains(CANARY_SECRET),
        "oxidepm_logs leaked secret: {log_blob}"
    );
    assert!(
        log_blob.contains("<redacted>"),
        "expected daemon redaction marker in logs: {log_blob}"
    );

    // 6. oxidepm_reap_list
    let (reap, err) = mcp.call_tool(15, "oxidepm_reap_list", json!({}));
    assert!(!err, "reap_list error: {reap}");
    assert_eq!(reap["list"], true);

    // 7. oxidepm_adapter_list
    let (alist, err) = mcp.call_tool(16, "oxidepm_adapter_list", json!({ "enabled_only": true }));
    assert!(!err, "adapter_list error: {alist}");
    assert!(alist["adapters"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["name"] == "mcp" && a["manifest"]["ai_driven"] == true));

    // 8. oxidepm_adapter_info
    let (ainfo, err) = mcp.call_tool(17, "oxidepm_adapter_info", json!({ "name": "mcp" }));
    assert!(!err, "adapter_info error: {ainfo}");
    assert_eq!(ainfo["manifest"]["name"], "mcp");
    assert_eq!(ainfo["manifest"]["ai_driven"], true);
    assert!(ainfo["enforced"]["enforced"].is_array());

    // 9. oxidepm_adapter_check
    let (acheck, err) = mcp.call_tool(18, "oxidepm_adapter_check", json!({ "name": "mcp" }));
    assert!(!err, "adapter_check error: {acheck}");
    assert_eq!(acheck["checked_count"], 1);
    if env.allow_unenforced {
        assert_eq!(
            acheck["adapters"][0]["status"], "fail",
            "expected adapter_check to flag missing enforcement on ABI 8: {acheck}"
        );
        let findings = acheck["adapters"][0]["findings"].as_array().unwrap();
        assert!(findings
            .iter()
            .any(|f| f["code"] == "sandbox_allow_unenforced"));
        assert!(findings
            .iter()
            .any(|f| f["code"] == "sandbox_enforcement_missing"));
    } else {
        assert_eq!(
            acheck["adapters"][0]["status"], "ok",
            "expected clean mcp audit: {acheck}"
        );
    }

    // 10. oxidepm_doctor (includes live audit chain verification via audit-read)
    let (doctor, err) = mcp.call_tool(19, "oxidepm_doctor", json!({}));
    assert!(!err, "doctor error: {doctor}");
    assert_eq!(doctor["audit"]["verification"]["available"], true);
    assert_eq!(doctor["audit"]["verification"]["main"]["ok"], true);
    assert_eq!(doctor["audit"]["verification"]["security"]["ok"], true);
    if env.allow_unenforced {
        assert_eq!(
            doctor["healthy"], false,
            "doctor should report unenforced adapter: {doctor}"
        );
    } else {
        assert_eq!(doctor["healthy"], true, "doctor unhealthy: {doctor}");
    }

    // 10b. oxidepm_audit_tail (filtering + truncation) and oxidepm_audit_verify (main + security + expect_head)
    let (tail_all, err) = mcp.call_tool(
        26,
        "oxidepm_audit_tail",
        json!({ "limit": 20, "actor": "adapter:mcp" }),
    );
    assert!(!err, "audit_tail error: {tail_all}");
    assert_eq!(tail_all["file"], "audit.jsonl");
    assert!(
        tail_all["count"].as_u64().unwrap_or(0) >= 2,
        "expected >=2 adapter:mcp audit entries: {tail_all}"
    );

    let (tail_trunc, err) = mcp.call_tool(
        27,
        "oxidepm_audit_tail",
        json!({ "limit": 1, "actor": "adapter:mcp" }),
    );
    assert!(!err, "audit_tail truncated error: {tail_trunc}");
    assert_eq!(tail_trunc["count"], 1);
    assert_eq!(tail_trunc["truncated"], true);
    assert!(tail_trunc["matched"].as_u64().unwrap_or(0) >= 2);

    let (tail_sec, err) = mcp.call_tool(
        28,
        "oxidepm_audit_tail",
        json!({ "limit": 10, "security": true }),
    );
    assert!(!err, "audit_tail security error: {tail_sec}");
    assert_eq!(tail_sec["file"], "audit-security.jsonl");
    assert_eq!(tail_sec["security"], true);

    let (verify_main, err) = mcp.call_tool(29, "oxidepm_audit_verify", json!({}));
    assert!(!err, "audit_verify error: {verify_main}");
    assert_eq!(verify_main["ok"], true, "audit chain not ok: {verify_main}");
    assert_eq!(verify_main["file"], "audit.jsonl");
    let head = verify_main["head"].as_str().expect("audit head hash");
    assert!(head.len() >= 12);

    let head_prefix = &head[..12];
    let (verify_cp, err) = mcp.call_tool(
        40,
        "oxidepm_audit_verify",
        json!({ "expect_head": head_prefix }),
    );
    assert!(!err, "audit_verify expect_head error: {verify_cp}");
    assert_eq!(verify_cp["ok"], true);
    assert!(
        verify_cp["checkpoint"].is_object(),
        "expected checkpoint match for {head_prefix}: {verify_cp}"
    );

    let (verify_sec, err) = mcp.call_tool(41, "oxidepm_audit_verify", json!({ "security": true }));
    assert!(!err, "audit_verify security error: {verify_sec}");
    assert_eq!(verify_sec["ok"], true);
    assert_eq!(verify_sec["file"], "audit-security.jsonl");

    // 11-15. Approval inbox end-to-end: propose remove mcp -> list -> show -> cancel
    let (prop, err) = mcp.call_tool(
        20,
        "oxidepm_adapter_propose",
        json!({
            "action": "remove",
            "name": "mcp",
            "purpose": "Integration test proposal"
        }),
    );
    assert!(!err, "adapter_propose error: {prop}");
    let approval_id = prop["approval"]["id"]
        .as_str()
        .expect("approval id")
        .to_string();
    assert!(approval_id.starts_with("apr_"));
    assert!(
        prop["preflight_warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("mcp")),
        "expected self-removal warning: {prop}"
    );

    // Verify visible via CLI `oxidepm approvals list`
    let cli_list = env.cli(&["--json", "approvals", "list"]);
    assert_eq!(
        cli_list.code,
        0,
        "approvals list failed: {}",
        cli_list.all()
    );
    assert!(
        cli_list.stdout.contains(&approval_id),
        "approval {approval_id} missing from CLI list: {}",
        cli_list.stdout
    );

    let (apr_list, err) = mcp.call_tool(21, "oxidepm_approval_list", json!({ "state": "pending" }));
    assert!(!err, "approval_list error: {apr_list}");
    assert!(apr_list["approvals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == approval_id));

    let (apr_show, err) = mcp.call_tool(22, "oxidepm_approval_show", json!({ "id": approval_id }));
    assert!(!err, "approval_show error: {apr_show}");
    assert_eq!(apr_show["approval"]["state"], "pending");

    let (apr_cancel, err) =
        mcp.call_tool(23, "oxidepm_approval_cancel", json!({ "id": approval_id }));
    assert!(!err, "approval_cancel error: {apr_cancel}");
    assert_eq!(apr_cancel["approval"]["state"], "cancelled");

    // General approval request + cancel
    let (gen_req, err) = mcp.call_tool(
        24,
        "oxidepm_approval_request",
        json!({
            "kind": "process.restart",
            "subject": format!("restart {app_name}"),
            "purpose": "Integration test general approval",
            "ttl_secs": 300
        }),
    );
    assert!(!err, "approval_request error: {gen_req}");
    let gen_id = gen_req["approval"]["id"].as_str().unwrap().to_string();
    let (_, err) = mcp.call_tool(25, "oxidepm_approval_cancel", json!({ "id": gen_id }));
    assert!(!err);

    // resources/read for all 4 static URIs and both templates
    for (idx, uri) in [
        "oxidepm://daemon/status",
        "oxidepm://apps",
        "oxidepm://adapters",
        "oxidepm://doctor",
        &format!("oxidepm://apps/{app_name}"),
        "oxidepm://adapters/mcp",
    ]
    .iter()
    .enumerate()
    {
        let req_id = 30 + idx as i64;
        mcp.send_json(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "resources/read",
            "params": { "uri": uri }
        }));
        let resp = mcp.read_json();
        assert_eq!(resp["id"], req_id);
        let content = &resp["result"]["contents"][0];
        assert_eq!(
            content["uri"], *uri,
            "unexpected resource reply for {uri}: {resp}"
        );
        assert_eq!(content["mimeType"], "application/json");
        let text = content["text"].as_str().unwrap();
        assert!(
            !text.contains(CANARY_SECRET),
            "resource {uri} leaked secret!"
        );
        let parsed: Value = serde_json::from_str(text).expect("resource JSON");
        assert!(parsed.is_object());
    }

    // Close stdin -> clean exit 0, adapter process exits cleanly
    let (code, stderr) = mcp.close_and_wait();
    assert_eq!(code, 0, "oxidepm mcp exited with {code}, stderr:\n{stderr}");
    assert!(
        wait_for(10, || env.adapter_pids().is_empty()),
        "adapter process lingered after session EOF: {:?}",
        env.adapter_pids()
    );
}

#[test]
fn ai_and_human_callers_run_full_mcp_session_with_redaction_and_audit_attribution() {
    let env = Env::new();

    // Start an app with a secret env var that logs the secret and stays alive
    let started = env.start_app_with_env(
        "canary-app",
        "echo \"boot secret=$SECRET_TOKEN\"; sleep 60",
        &[("SECRET_TOKEN", CANARY_SECRET)],
        &["demo"],
    );
    assert_eq!(started["type"], "started", "start failed: {started}");
    env.wait_running("canary-app");

    // Wait briefly until the stdout line has landed in the app log file
    assert!(
        wait_for(10, || {
            let logs = env.rpc(json!({
                "type": "logs",
                "selector": { "by": "name", "value": "canary-app" },
                "lines": 10,
                "follow": false,
                "stdout": true,
                "stderr": false
            }));
            logs["lines"].as_array().is_some_and(|arr| !arr.is_empty())
        }),
        "canary-app did not write log line in time"
    );

    // 1. Run full session as AI caller (`OXIDEPM_ACTOR=ai:demo`)
    exercise_full_session(&env, Some("ai:demo"), "canary-app");

    // Allow the daemon's 50 req/s adapter token bucket to refill between back-to-back full sessions
    std::thread::sleep(std::time::Duration::from_millis(1200));

    // 2. Run full session as human caller (no OXIDEPM_ACTOR)
    exercise_full_session(&env, None, "canary-app");

    // 3. Verify daemon audit.jsonl recorded both session open for ai:demo AND
    // adapter:mcp requests on channel adapter_session with end_user carrying ai:demo
    let audit = env.audit_lines();
    assert!(!audit.is_empty(), "expected audit log entries");

    let has_session_open = audit.iter().any(|rec| {
        rec["op"] == "adapter session"
            && rec["actor"]["class"] == "ai"
            && rec["actor"]["label"] == "demo"
            && rec["decision"] == "allow"
    });
    assert!(
        has_session_open,
        "missing ai:demo adapter session open in audit log: {audit:?}"
    );

    let has_end_user_rpc = audit.iter().any(|rec| {
        rec["actor"]["class"] == "adapter"
            && rec["actor"]["label"] == "mcp"
            && rec["actor"]["via"] == "adapter_session"
            && rec["end_user"] == "ai:demo"
    });
    assert!(
        has_end_user_rpc,
        "missing adapter:mcp adapter_session entry with end_user=ai:demo in audit log"
    );
}

#[test]
fn oversized_and_malformed_input_resilience_over_real_pipes() {
    let env = Env::new();
    let mut mcp = env.spawn_mcp(Some("ai:demo"));

    let init = mcp.initialize("2025-03-26");
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    // 1. Malformed JSON -> -32700
    mcp.send_raw(b"{not valid json\n");
    let err1 = mcp.read_json();
    assert_eq!(err1["error"]["code"], -32700);

    // 2. Oversized line (> 256 KiB) -> -32600 without killing session
    let mut big = vec![b'x'; 256 * 1024 + 512];
    big.push(b'\n');
    mcp.send_raw(&big);
    let err2 = mcp.read_json();
    assert_eq!(err2["error"]["code"], -32600);
    assert!(err2["error"]["message"]
        .as_str()
        .unwrap()
        .contains("256 KiB"));

    // 3. Unknown tool -> -32602
    mcp.send_json(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": { "name": "oxidepm_nonexistent", "arguments": {} }
    }));
    let err3 = mcp.read_json();
    assert_eq!(err3["id"], 7);
    assert_eq!(err3["error"]["code"], -32602);

    // 4. Subsequent valid ping still succeeds cleanly
    mcp.send_json(&json!({ "jsonrpc": "2.0", "id": 8, "method": "ping" }));
    let ok = mcp.read_json();
    assert_eq!(ok["id"], 8);
    assert_eq!(ok["result"], json!({}));

    let (code, stderr) = mcp.close_and_wait();
    assert_eq!(code, 0, "stderr:\n{stderr}");

    // Confirm zero daemon protocol strikes were tripped
    let info = env.adapter_info();
    assert_eq!(info["strikes"], 0, "unexpected strikes: {info}");
    assert_eq!(info["crashes"], 0, "unexpected crashes: {info}");
}

#[test]
fn unexpected_cli_arguments_fail_without_polluting_stdout() {
    let env = Env::new();
    let run = env.cli(&["mcp", "--unexpected"]);
    assert_eq!(run.code, 2, "expected exit code 2, got {}", run.all());
    assert!(
        run.stdout.is_empty(),
        "stdout must stay empty on arg error, got: {:?}",
        run.stdout
    );
}

#[test]
fn audit_verify_and_doctor_detect_tampered_audit_chain() {
    let env = Env::new();

    // Generate several chained audit entries via a real MCP session
    {
        let mut mcp = env.spawn_mcp(Some("ai:demo"));
        mcp.initialize("2025-06-18");
        let (_, err) = mcp.call_tool(10, "oxidepm_daemon_status", json!({}));
        assert!(!err);
        let (_, err) = mcp.call_tool(11, "oxidepm_status", json!({}));
        assert!(!err);
        let (ver, err) = mcp.call_tool(12, "oxidepm_audit_verify", json!({}));
        assert!(!err);
        assert_eq!(ver["ok"], true, "expected clean chain before tamper: {ver}");
        assert!(ver["lines"].as_u64().unwrap_or(0) >= 2);
        let (code, stderr) = mcp.close_and_wait();
        assert_eq!(code, 0, "stderr:\n{stderr}");
    }

    // Tamper with the first line of audit.jsonl to break the hash chain
    let audit_path = env.home.join("audit").join("audit.jsonl");
    let raw = std::fs::read_to_string(&audit_path).expect("read audit.jsonl");
    let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
    assert!(lines.len() >= 2, "expected at least 2 audit lines");
    let mut first: Value = serde_json::from_str(&lines[0]).expect("parse first audit line");
    first["op"] = json!("tampered-op");
    lines[0] = serde_json::to_string(&first).unwrap();
    let mut rewritten = lines.join("\n");
    rewritten.push('\n');
    std::fs::write(&audit_path, rewritten).expect("rewrite tampered audit.jsonl");

    // Verify both oxidepm_audit_verify and oxidepm_doctor detect the broken chain
    let mut mcp = env.spawn_mcp(Some("ai:demo"));
    mcp.initialize("2025-06-18");

    let (ver, err) = mcp.call_tool(20, "oxidepm_audit_verify", json!({}));
    assert!(!err, "audit_verify returned tool error: {ver}");
    assert_eq!(ver["ok"], false, "expected tampered chain failure: {ver}");
    assert!(
        ver["break"].is_object(),
        "expected break details on tampered chain: {ver}"
    );

    let (doc, err) = mcp.call_tool(21, "oxidepm_doctor", json!({}));
    assert!(!err, "doctor error: {doc}");
    assert_eq!(
        doc["healthy"], false,
        "doctor must flag tampered chain: {doc}"
    );
    assert_eq!(doc["audit"]["verification"]["main"]["ok"], false);
    assert!(
        doc["recommendations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.as_str().unwrap().contains("oxidepm audit --verify")),
        "expected audit verify recommendation: {doc}"
    );

    let (code, stderr) = mcp.close_and_wait();
    assert_eq!(code, 0, "stderr:\n{stderr}");
}
