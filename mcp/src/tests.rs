//! Unit tests for protocol framing, adapter security checks, all 15 tools, and all 6 resources.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::BufReader;
use tokio::sync::Notify;

use crate::check::{audit_adapter, AdapterRecord, AppRuntimeRef, FindingSeverity};
use crate::daemon::{Daemon, DaemonError};
use crate::protocol::{
    negotiate_protocol_version, parse_message, read_bounded_line, IncomingMessage, LineRead,
    ERR_INVALID_PARAMS, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, ERR_PARSE,
    ERR_RESOURCE_NOT_FOUND, MAX_LINE_BYTES,
};
use crate::server::{run_stdio, McpServer};
use crate::tools::sanitize_log_line;
use crate::MANIFEST_JSON;

const APPROVAL_ID: &str = "apr_0123456789abcdef0123456789abcdef";

type RpcOverride = Box<dyn Fn(&Value) -> Option<Result<Value, DaemonError>> + Send + Sync>;

/// Deterministic in-memory fake daemon capturing all requests and audit notes.
#[derive(Default)]
struct FakeDaemon {
    requests: Mutex<Vec<Value>>,
    audit_notes: Mutex<Vec<String>>,
    handlers: Mutex<Vec<RpcOverride>>,
    apps_status: Mutex<Vec<Value>>,
    apps_snapshot: Mutex<Vec<Value>>,
    adapters: Mutex<Vec<Value>>,
    reap_jobs: Mutex<Vec<Value>>,
    daemon_audit_state: Mutex<String>,
    supports_audit_read: Mutex<bool>,
}

impl FakeDaemon {
    fn new() -> Arc<Self> {
        let mcp_manifest = MANIFEST_JSON.to_string();
        let node_manifest = json!({
            "schema": 1,
            "name": "runtime-node",
            "version": "0.5.0",
            "kind": "tool",
            "summary": "Node runtime adapter.",
            "protocol": [1],
            "min_daemon": "0.5.0",
            "exec": "oxidepm-runtime-node",
            "provides": { "runtimes": ["node", "npm"], "programs": ["node", "npm"] },
            "permissions": {
                "host": { "level": "read", "scope": "all" },
                "network": { "mode": "none" },
                "fs": { "read": [], "write": [] },
                "spawn": { "mode": "none" },
                "requires_enforcement": ["fs_read", "fs_write", "network", "spawn"]
            }
        })
        .to_string();
        let sentinel_manifest = json!({
            "schema": 1,
            "name": "sentinel",
            "version": "0.5.0",
            "kind": "service",
            "summary": "Sentinel monitor.",
            "protocol": [1],
            "min_daemon": "0.5.0",
            "exec": "oxidepm-sentinel",
            "provides": {},
            "permissions": {
                "host": { "level": "lifecycle", "scope": "opted-in", "admission": true },
                "events": ["lifecycle", "log"],
                "network": { "mode": "none" },
                "fs": { "read": ["$STATE"], "write": ["$STATE"] },
                "spawn": { "mode": "none" },
                "requires_enforcement": ["fs_write", "network", "spawn"]
            }
        })
        .to_string();

        let d = Self {
            daemon_audit_state: Mutex::new("ok".to_string()),
            supports_audit_read: Mutex::new(true),
            ..Default::default()
        };

        *d.apps_status.lock().unwrap() = vec![
            json!({
                "spec": {
                    "id": 1,
                    "name": "api",
                    "mode": "node",
                    "command": "server.js",
                    "args": ["--port", "3000"],
                    "cwd": "/srv/api",
                    "env": { "API_KEY": "<redacted>" },
                    "tags": ["web", "prod"],
                    "instances": 2,
                    "instance_id": null,
                    "protected": true,
                    "ai_control": false
                },
                "state": {
                    "app_id": 1,
                    "pid": null,
                    "status": "running",
                    "restarts": 0,
                    "healthy": true,
                    "last_error": null
                }
            }),
            json!({
                "spec": {
                    "id": 2,
                    "name": "api-0",
                    "mode": "node",
                    "command": "server.js",
                    "args": [],
                    "cwd": "/srv/api",
                    "env": {},
                    "tags": ["web"],
                    "instances": 1,
                    "instance_id": 0,
                    "protected": true,
                    "ai_control": false
                },
                "state": {
                    "app_id": 2,
                    "pid": 4242,
                    "status": "running",
                    "restarts": 1,
                    "healthy": true,
                    "last_error": null
                }
            }),
        ];

        *d.apps_snapshot.lock().unwrap() = vec![
            json!({
                "id": 1,
                "name": "api",
                "state": "running",
                "desired": "running",
                "pid": null,
                "tree": { "process_count": 0, "cpu_percent": 0.0, "memory_bytes": 0 },
                "seconds_since_output": null,
                "restarts": 0,
                "hold_reason": null,
                "hold_until": null,
                "wait_reason": null,
                "health": { "healthy": true, "last_check_at": null, "failures": 0 },
                "last_exit": null
            }),
            json!({
                "id": 2,
                "name": "api-0",
                "state": "running",
                "desired": "running",
                "pid": 4242,
                "tree": { "process_count": 2, "cpu_percent": 1.5, "memory_bytes": 1048576 },
                "seconds_since_output": 3,
                "restarts": 1,
                "hold_reason": null,
                "hold_until": null,
                "wait_reason": null,
                "health": { "healthy": true, "last_check_at": null, "failures": 0 },
                "last_exit": { "code": 0, "signal": null }
            }),
        ];

        *d.adapters.lock().unwrap() = vec![
            json!({
                "name": "mcp",
                "kind": "tool",
                "version": "0.5.0",
                "summary": "MCP server",
                "source": "pinned:local",
                "trust": "pinned",
                "enabled": true,
                "state": "stopped",
                "note": null,
                "fingerprint": "fp-mcp",
                "exe_sha256": "a".repeat(64),
                "manifest_json": mcp_manifest,
                "grant_json": json!({
                    "host": { "level": "read", "scope": "all" },
                    "events": [],
                    "env_pass": [],
                    "network": { "mode": "none", "hosts": [], "listen": [] },
                    "fs": { "read": [], "write": [] },
                    "spawn": { "mode": "none", "names": [] },
                    "memory_mb": 64,
                    "requires_enforcement": ["fs_read", "fs_write", "network", "spawn"]
                }).to_string(),
                "enforced_json": json!({
                    "allow_unenforced": false,
                    "enforced": ["fs_read", "fs_write", "network", "spawn"],
                    "unix_reachable": []
                }).to_string(),
                "prev_version": null,
                "yanked": null,
                "stderr_tail": [],
                "crashes": 0,
                "strikes": 0,
                "installed_at": "2026-12-06T00:00:00Z"
            }),
            json!({
                "name": "runtime-node",
                "kind": "tool",
                "version": "0.5.0",
                "summary": "Node runtime",
                "source": "bundled",
                "trust": "signed:release-key",
                "enabled": false,
                "state": "disabled",
                "note": null,
                "fingerprint": "fp-node",
                "exe_sha256": "b".repeat(64),
                "manifest_json": node_manifest,
                "grant_json": null,
                "enforced_json": null,
                "prev_version": "0.4.0",
                "yanked": null,
                "stderr_tail": [],
                "crashes": 0,
                "strikes": 0,
                "installed_at": "2026-12-06T00:00:00Z"
            }),
            json!({
                "name": "sentinel",
                "kind": "service",
                "version": "0.5.0",
                "summary": "Sentinel monitor",
                "source": "pinned:local",
                "trust": "signed:release-key",
                "enabled": true,
                "state": "ready",
                "note": null,
                "fingerprint": "fp-sentinel",
                "exe_sha256": "c".repeat(64),
                "manifest_json": sentinel_manifest,
                "grant_json": json!({
                    "host": { "level": "lifecycle", "scope": "opted-in", "admission": true },
                    "events": ["lifecycle", "log"],
                    "env_pass": [],
                    "network": { "mode": "none", "hosts": [], "listen": [] },
                    "fs": { "read": ["$STATE"], "write": ["$STATE"] },
                    "spawn": { "mode": "none", "names": [] },
                    "memory_mb": 128,
                    "requires_enforcement": ["fs_write", "network", "spawn"]
                }).to_string(),
                "enforced_json": json!({
                    "allow_unenforced": false,
                    "enforced": ["fs_write", "network", "spawn"],
                    "unix_reachable": []
                }).to_string(),
                "prev_version": null,
                "yanked": null,
                "stderr_tail": [],
                "crashes": 0,
                "strikes": 0,
                "installed_at": "2026-12-06T00:00:00Z"
            }),
        ];

        Arc::new(d)
    }

    fn override_handler(
        &self,
        f: impl Fn(&Value) -> Option<Result<Value, DaemonError>> + Send + Sync + 'static,
    ) {
        self.handlers.lock().unwrap().push(Box::new(f));
    }

    fn recorded_requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    fn recorded_notes(&self) -> Vec<String> {
        self.audit_notes.lock().unwrap().clone()
    }
}

#[async_trait]
impl Daemon for FakeDaemon {
    async fn call(&self, request: Value) -> Result<Value, DaemonError> {
        self.requests.lock().unwrap().push(request.clone());
        for handler in self.handlers.lock().unwrap().iter().rev() {
            if let Some(res) = handler(&request) {
                return res;
            }
        }
        match request["type"].as_str().unwrap_or("") {
            "hello" => {
                let mut features = vec!["envelope", "approvals", "reap"];
                if *self.supports_audit_read.lock().unwrap() {
                    features.push("audit-read");
                }
                Ok(json!({
                    "type": "hello",
                    "protocol_min": 2,
                    "protocol_max": 2,
                    "daemon_version": "0.5.0",
                    "pid": 1234,
                    "started_at": "2026-12-06T00:00:00Z",
                    "phase": { "state": "ready" },
                    "features": features
                }))
            }
            "daemon_status" => Ok(json!({
                "type": "daemon_status",
                "audit": self.daemon_audit_state.lock().unwrap().clone(),
                "audit_lost": 0,
                "agent_socket": true,
                "adapters": [
                    { "name": "mcp", "state": "stopped" },
                    { "name": "runtime-node", "state": "disabled" },
                    { "name": "sentinel", "state": "ready" }
                ],
                "warnings": [],
                "sandbox": {
                    "landlock_abi": 8,
                    "landlock_unix_connect": true,
                    "seccomp": true,
                    "no_new_privs": true,
                    "ptrace_scope": 1,
                    "cgroup_delegated": true,
                    "launcher": true,
                    "summary": "Landlock ABI 8, seccomp"
                }
            })),
            "status" => Ok(json!({
                "type": "status",
                "apps": self.apps_status.lock().unwrap().clone()
            })),
            "status_snapshot" => Ok(json!({
                "type": "status_snapshot",
                "apps": self.apps_snapshot.lock().unwrap().clone()
            })),
            "show" => {
                let sel = &request["selector"];
                let apps = self.apps_status.lock().unwrap().clone();
                let found = apps.into_iter().find(|a| {
                    if sel["by"] == "id" {
                        a["spec"]["id"] == sel["value"]
                    } else {
                        a["spec"]["name"] == sel["value"]
                    }
                });
                match found {
                    Some(app) => Ok(json!({ "type": "show", "app": app })),
                    None => Ok(json!({
                        "type": "error",
                        "code": "E_APP_NOT_FOUND",
                        "message": "app not found"
                    })),
                }
            }
            "describe" => {
                let sel = &request["selector"];
                if sel["value"] == "missing" {
                    Ok(json!({
                        "type": "error",
                        "code": "E_APP_NOT_FOUND",
                        "message": "app not found"
                    }))
                } else {
                    Ok(json!({
                        "type": "described",
                        "name": "api",
                        "command": "server.js",
                        "args": ["--port", "3000"],
                        "cwd": "/srv/api",
                        "runtime": "node",
                        "env": { "API_KEY": "<redacted>" },
                        "reload": null
                    }))
                }
            }
            "logs" => Ok(json!({
                "type": "log_lines",
                "lines": [
                    "\x1b[32mready\x1b[0m on port 3000",
                    "token=<redacted>\tclean\u{202e}line"
                ]
            })),
            "reap" => Ok(json!({
                "type": "reaped",
                "method": "list",
                "list": true,
                "jobs": self.reap_jobs.lock().unwrap().clone()
            })),
            "adapter" => match request["op"].as_str().unwrap_or("") {
                "list" => Ok(json!({
                    "type": "adapter",
                    "kind": "list",
                    "adapters": self.adapters.lock().unwrap().clone()
                })),
                "info" => {
                    let name = request["name"].as_str().unwrap_or("");
                    let found = self
                        .adapters
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|a| a["name"] == name)
                        .cloned();
                    match found {
                        Some(adapter) => Ok(json!({
                            "type": "adapter",
                            "kind": "info",
                            "adapter": adapter
                        })),
                        None => Ok(json!({
                            "type": "error",
                            "code": "E_ADAPTER_NOT_FOUND",
                            "message": format!("adapter '{name}' not found")
                        })),
                    }
                }
                _ => Ok(json!({
                    "type": "error",
                    "code": "E_POLICY_DENIED",
                    "message": "read-only host level"
                })),
            },
            "approval.request" => Ok(json!({
                "type": "approval",
                "approval": {
                    "id": APPROVAL_ID,
                    "requester": "adapter:mcp",
                    "requester_via": "adapter",
                    "kind": request["kind"],
                    "subject": request["subject"],
                    "subject_sha256": request["subject_sha256"],
                    "purpose": request["purpose"],
                    "state": "pending",
                    "created_at": "2026-12-06T00:00:00Z",
                    "expires_at": "2026-12-06T00:15:00Z",
                    "decider": null,
                    "decided_at": null,
                    "decision_note": null,
                    "consumed_at": null
                }
            })),
            "approval.list" => Ok(json!({
                "type": "approvals",
                "approvals": [{
                    "id": APPROVAL_ID,
                    "requester": "adapter:mcp",
                    "requester_via": "adapter",
                    "kind": "adapter.remove",
                    "subject": "adapter remove mcp",
                    "subject_sha256": "a".repeat(64),
                    "purpose": "test",
                    "state": "pending",
                    "created_at": "2026-12-06T00:00:00Z",
                    "expires_at": "2026-12-06T00:15:00Z"
                }],
                "next_offset": null
            })),
            "approval.show" => Ok(json!({
                "type": "approval",
                "approval": {
                    "id": request["id"],
                    "requester": "adapter:mcp",
                    "requester_via": "adapter",
                    "kind": "adapter.remove",
                    "subject": "adapter remove mcp",
                    "subject_sha256": "a".repeat(64),
                    "purpose": "test",
                    "state": "pending",
                    "created_at": "2026-12-06T00:00:00Z",
                    "expires_at": "2026-12-06T00:15:00Z"
                }
            })),
            "approval.cancel" => Ok(json!({
                "type": "approval",
                "approval": {
                    "id": request["id"],
                    "requester": "adapter:mcp",
                    "requester_via": "adapter",
                    "kind": "adapter.remove",
                    "subject": "adapter remove mcp",
                    "subject_sha256": "a".repeat(64),
                    "purpose": "test",
                    "state": "cancelled",
                    "created_at": "2026-12-06T00:00:00Z",
                    "expires_at": "2026-12-06T00:15:00Z"
                }
            })),
            "audit.tail" => {
                if !*self.supports_audit_read.lock().unwrap() {
                    return Err(DaemonError::new(
                        None::<String>,
                        "unknown variant `audit.tail`",
                    ));
                }
                let security = request["security"].as_bool().unwrap_or(false);
                let file = if security {
                    "audit-security.jsonl"
                } else {
                    "audit.jsonl"
                };
                Ok(json!({
                    "type": "audit_lines",
                    "file": file,
                    "lines": [
                        {
                            "seq": 2,
                            "ts": "2026-12-06T00:01:00Z",
                            "phase": "decision",
                            "op": "status",
                            "actor": { "class": "adapter", "label": "mcp", "via": "adapter_session" },
                            "decision": "allow"
                        }
                    ],
                    "matched": 5,
                    "truncated": true
                }))
            }
            "audit.verify" => {
                if !*self.supports_audit_read.lock().unwrap() {
                    return Err(DaemonError::new(
                        None::<String>,
                        "unknown variant `audit.verify`",
                    ));
                }
                let security = request["security"].as_bool().unwrap_or(false);
                let file = if security {
                    "audit-security.jsonl"
                } else {
                    "audit.jsonl"
                };
                let checkpoint = request.get("expect_head").and_then(Value::as_str).map(|_| {
                    json!({
                        "file": file,
                        "line": 2,
                        "following": 0
                    })
                });
                Ok(json!({
                    "type": "audit_verified",
                    "file": file,
                    "ok": true,
                    "files_checked": 1,
                    "lines": 2,
                    "first_ts": "2026-12-06T00:00:00Z",
                    "last_ts": "2026-12-06T00:01:00Z",
                    "head": "0123456789abcdef0123456789abcdef",
                    "break": null,
                    "window_starts_after_rotation": false,
                    "torn_writes": [],
                    "torn_writes_more": 0,
                    "checkpoint": checkpoint,
                    "checkpoint_outside_window": false
                }))
            }
            other => Ok(json!({
                "type": "error",
                "code": "E_UNSUPPORTED",
                "message": format!("unexpected request {other}")
            })),
        }
    }

    async fn audit_note(&self, text: &str) -> Result<(), DaemonError> {
        self.audit_notes.lock().unwrap().push(text.to_string());
        Ok(())
    }
}

async fn initialized_server(daemon: Arc<FakeDaemon>) -> McpServer {
    let mut server = McpServer::new(daemon);
    let reply = server
        .handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" }
            })
            .to_string(),
        )
        .await
        .unwrap();
    assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
    server
}

async fn call_tool(server: &mut McpServer, name: &str, arguments: Value) -> (Value, bool) {
    let req = json!({
        "jsonrpc": "2.0",
        "id": "call-1",
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    });
    let resp = server.handle_line(&req.to_string()).await.unwrap();
    assert!(
        resp.get("result").is_some(),
        "expected tool result for {name}, got {resp}"
    );
    let is_error = resp["result"]["isError"].as_bool().unwrap_or(false);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).expect("tool text is JSON");
    (parsed, is_error)
}

// ---- Protocol & Framing Tests -----------------------------------------------------------------

#[test]
fn protocol_version_negotiation_supports_three_versions_and_fallback() {
    assert_eq!(negotiate_protocol_version(Some("2025-06-18")), "2025-06-18");
    assert_eq!(negotiate_protocol_version(Some("2025-03-26")), "2025-03-26");
    assert_eq!(negotiate_protocol_version(Some("2024-11-05")), "2024-11-05");
    assert_eq!(negotiate_protocol_version(Some("2099-01-01")), "2025-03-26");
    assert_eq!(negotiate_protocol_version(None), "2025-03-26");
}

#[test]
fn parse_message_rejects_malformed_batches_and_wrong_version() {
    assert_eq!(parse_message("   "), IncomingMessage::Blank);

    let err = parse_message("{not json");
    assert!(matches!(
        err,
        IncomingMessage::Error {
            code: ERR_PARSE,
            ..
        }
    ));

    let batch = parse_message(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#);
    assert!(matches!(
        batch,
        IncomingMessage::Error {
            code: ERR_INVALID_REQUEST,
            ..
        }
    ));

    let wrong_ver = parse_message(r#"{"jsonrpc":"1.0","id":7,"method":"ping"}"#);
    assert!(matches!(
        wrong_ver,
        IncomingMessage::Error {
            id,
            code: ERR_INVALID_REQUEST,
            ..
        } if id == json!(7)
    ));

    let bad_id = parse_message(r#"{"jsonrpc":"2.0","id":{"x":1},"method":"ping"}"#);
    assert!(matches!(
        bad_id,
        IncomingMessage::Error {
            code: ERR_INVALID_REQUEST,
            ..
        }
    ));
}

#[tokio::test]
async fn lifecycle_gating_notifications_and_unknown_methods() {
    let daemon = FakeDaemon::new();
    let mut server = McpServer::new(daemon);

    // Pre-initialize: ping works, notifications are silent, tools/list is refused (-32600)
    let ping = server
        .handle_line(r#"{"jsonrpc":"2.0","id":"p1","method":"ping"}"#)
        .await
        .unwrap();
    assert_eq!(ping["id"], "p1");
    assert_eq!(ping["result"], json!({}));

    assert!(server
        .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await
        .is_none());

    let pre_init = server
        .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
        .await
        .unwrap();
    assert_eq!(pre_init["error"]["code"], ERR_INVALID_REQUEST);

    // Initialize succeeds and echoes negotiated version & capabilities
    let init = server
        .handle_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
        )
        .await
        .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "oxidepm-mcp");
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        false
    );
    assert_eq!(
        init["result"]["capabilities"]["resources"]["subscribe"],
        false
    );

    // Notifications after init produce no reply
    assert!(server
        .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await
        .is_none());
    assert!(server
        .handle_line(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":9}}"#
        )
        .await
        .is_none());
    assert!(server
        .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/custom"}"#)
        .await
        .is_none());

    // Unknown method returns -32601
    let unknown = server
        .handle_line(r#"{"jsonrpc":"2.0","id":4,"method":"nonexistent/method"}"#)
        .await
        .unwrap();
    assert_eq!(unknown["error"]["code"], ERR_METHOD_NOT_FOUND);

    // Invalid tools/call params and unknown tool return -32602
    let bad_call = server
        .handle_line(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"arguments":{}}}"#)
        .await
        .unwrap();
    assert_eq!(bad_call["error"]["code"], ERR_INVALID_PARAMS);

    let unknown_tool = server
        .handle_line(
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"oxidepm_nope","arguments":{}}}"#,
        )
        .await
        .unwrap();
    assert_eq!(unknown_tool["error"]["code"], ERR_INVALID_PARAMS);
}

#[tokio::test]
async fn oversized_line_and_invalid_utf8_recover_cleanly_over_stdio() {
    let daemon = FakeDaemon::new();
    let mut input = Vec::new();
    // 1. Oversized line (> 256 KiB)
    input.extend_from_slice(&vec![b'a'; MAX_LINE_BYTES + 128]);
    input.push(b'\n');
    // 2. Invalid UTF-8 line
    input.extend_from_slice(&[0xff, 0xfe, b'\n']);
    // 3. Blank line (ignored)
    input.extend_from_slice(b"   \n");
    // 4. Valid ping line must still succeed!
    input.extend_from_slice(br#"{"jsonrpc":"2.0","id":99,"method":"ping"}"#);
    input.push(b'\n');

    let mut out = Vec::new();
    run_stdio(
        daemon,
        BufReader::new(input.as_slice()),
        &mut out,
        Arc::new(Notify::new()),
    )
    .await
    .unwrap();

    let text = String::from_utf8(out).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3, "got {lines:?}");
    assert_eq!(lines[0]["error"]["code"], ERR_INVALID_REQUEST);
    assert!(lines[0]["error"]["message"]
        .as_str()
        .unwrap()
        .contains("256 KiB"));
    assert_eq!(lines[1]["error"]["code"], ERR_PARSE);
    assert_eq!(lines[2]["id"], 99);
    assert_eq!(lines[2]["result"], json!({}));
}

#[tokio::test]
async fn eof_exits_with_zero_extra_stdout_bytes() {
    let daemon = FakeDaemon::new();
    let mut out = Vec::new();
    run_stdio(
        daemon,
        BufReader::new(&[][..]),
        &mut out,
        Arc::new(Notify::new()),
    )
    .await
    .unwrap();
    assert!(out.is_empty());
}

#[tokio::test]
async fn read_bounded_line_handles_exact_limit_and_crlf() {
    let exact = format!("{}\r\n", "x".repeat(16));
    let mut reader = BufReader::new(exact.as_bytes());
    assert_eq!(
        read_bounded_line(&mut reader, 17).await.unwrap(),
        LineRead::Line("x".repeat(16))
    );
    assert_eq!(
        read_bounded_line(&mut reader, 17).await.unwrap(),
        LineRead::Eof
    );
}

// ---- Adapter Audit Check Tests ----------------------------------------------------------------

fn base_adapter_record(name: &str, manifest: Value) -> AdapterRecord {
    AdapterRecord {
        name: name.to_string(),
        kind: "service".to_string(),
        version: "0.5.0".to_string(),
        summary: "test adapter".to_string(),
        source: "index".to_string(),
        trust: "signed:key-1".to_string(),
        enabled: true,
        state: "ready".to_string(),
        note: None,
        fingerprint: "fp".to_string(),
        exe_sha256: "a".repeat(64),
        manifest_json: manifest.to_string(),
        grant_json: None,
        enforced_json: Some(
            json!({
                "allow_unenforced": false,
                "enforced": ["fs_read", "fs_write", "network", "spawn"],
                "unix_reachable": []
            })
            .to_string(),
        ),
        prev_version: None,
        yanked: None,
        crashes: 0,
        strikes: 0,
        installed_at: "2026-12-06T00:00:00Z".to_string(),
    }
}

#[test]
fn check_detects_failed_yanked_crashes_unenforced_and_high_privileges() {
    let risky_manifest = json!({
        "schema": 1,
        "name": "risky",
        "version": "0.5.0",
        "kind": "service",
        "ai_driven": true,
        "summary": "Risky adapter",
        "protocol": [1],
        "min_daemon": "0.5.0",
        "exec": "oxidepm-risky",
        "provides": { "runtimes": ["ruby"] },
        "permissions": {
            "host": { "level": "admin", "scope": "all", "admission": true },
            "events": ["lifecycle", "log"],
            "network": { "mode": "outbound", "hosts": ["example.org"] },
            "fs": { "read": [], "write": ["$STATE", "$CWD"] },
            "spawn": { "mode": "any" },
            "requires_enforcement": ["fs_read", "fs_write", "network", "spawn"]
        }
    });

    let mut rec = base_adapter_record("risky", risky_manifest);
    rec.state = "failed".to_string();
    rec.note = Some("crashed on startup".to_string());
    rec.yanked = Some("security advisory".to_string());
    rec.prev_version = Some("0.4.9".to_string());
    rec.crashes = 3;
    rec.strikes = 2;
    rec.enforced_json = Some(
        json!({
            "allow_unenforced": true,
            "enforced": ["network", "spawn"],
            "unix_reachable": ["dbus"]
        })
        .to_string(),
    );

    let apps = vec![AppRuntimeRef {
        name: "rails-app".to_string(),
        mode: "ruby".to_string(),
    }];

    let audit = audit_adapter(&rec, &apps);
    assert_eq!(audit.status, "fail");
    assert_eq!(audit.dependent_apps, vec!["rails-app"]);

    let codes: Vec<&str> = audit.findings.iter().map(|f| f.code.as_str()).collect();
    for expected in [
        "adapter_state_failed",
        "adapter_note_present",
        "adapter_yanked",
        "adapter_rollback_available",
        "adapter_crashes",
        "adapter_protocol_strikes",
        "sandbox_allow_unenforced",
        "sandbox_enforcement_missing",
        "sandbox_unix_reachable",
        "privilege_host_admin",
        "privilege_host_admission",
        "privilege_network_outbound",
        "privilege_spawn_any",
        "privilege_fs_write_outside_state",
        "privilege_live_log_events",
        "ai_driven_write_host",
        "runtime_adapter_unavailable",
    ] {
        assert!(
            codes.contains(&expected),
            "missing finding {expected} in {codes:?}"
        );
    }
    assert!(audit
        .findings
        .iter()
        .any(|f| f.code == "ai_driven_write_host" && f.severity == FindingSeverity::Fail));
    assert!(audit
        .recommendations
        .iter()
        .any(|r| r.contains("oxidepm adapter rollback risky")));
}

// ---- Tools & Resources End-to-End Against FakeDaemon ------------------------------------------

#[tokio::test]
async fn all_15_tools_work_and_validate_inputs() {
    let daemon = FakeDaemon::new();
    let mut server = initialized_server(Arc::clone(&daemon)).await;

    // tools/list returns all 17 tools with annotations
    let list_resp = server
        .handle_line(r#"{"jsonrpc":"2.0","id":10,"method":"tools/list"}"#)
        .await
        .unwrap();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 17);
    for t in tools {
        assert!(t["inputSchema"].is_object());
        assert_eq!(t["annotations"]["openWorldHint"], false);
    }

    // 1. oxidepm_daemon_status
    let (ds, err) = call_tool(&mut server, "oxidepm_daemon_status", json!({})).await;
    assert!(!err);
    assert_eq!(ds["daemon_version"], "0.5.0");
    assert_eq!(ds["sandbox"]["landlock_abi"], 8);

    // 2. oxidepm_doctor (includes audit chain verification when daemon advertises audit-read)
    let (doc, err) = call_tool(&mut server, "oxidepm_doctor", json!({})).await;
    assert!(!err);
    assert_eq!(doc["healthy"], true);
    assert_eq!(doc["apps"]["total"], 2);
    assert_eq!(doc["adapters"]["total"], 3);
    assert_eq!(doc["audit"]["verification"]["available"], true);
    assert_eq!(doc["audit"]["verification"]["main"]["ok"], true);
    assert_eq!(doc["audit"]["verification"]["security"]["ok"], true);

    // 3. oxidepm_status (unfiltered + tag/state/name filtered)
    let (st, err) = call_tool(&mut server, "oxidepm_status", json!({})).await;
    assert!(!err);
    assert_eq!(st["count"], 2);
    let inst = st["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "api-0")
        .unwrap();
    assert_eq!(inst["cluster_parent"], "api");
    assert_eq!(inst["tree"]["process_count"], 2);

    let (st_tag, err) = call_tool(&mut server, "oxidepm_status", json!({ "tag": "@prod" })).await;
    assert!(!err);
    assert_eq!(st_tag["count"], 1);
    assert_eq!(st_tag["apps"][0]["name"], "api");

    // 4. oxidepm_show (by name, by ID, and daemon error mapping)
    let (show, err) = call_tool(&mut server, "oxidepm_show", json!({ "app": "api" })).await;
    assert!(!err);
    assert_eq!(show["app"]["spec"]["name"], "api");
    assert_eq!(show["app"]["spec"]["env"]["API_KEY"], "<redacted>");

    let (show_id, err) = call_tool(&mut server, "oxidepm_show", json!({ "app": "2" })).await;
    assert!(!err);
    assert_eq!(show_id["app"]["spec"]["name"], "api-0");

    let (show_missing, err) =
        call_tool(&mut server, "oxidepm_show", json!({ "app": "missing" })).await;
    assert!(err);
    assert_eq!(show_missing["error"]["code"], "E_APP_NOT_FOUND");

    // 5. oxidepm_describe
    let (desc, err) = call_tool(&mut server, "oxidepm_describe", json!({ "app": "api" })).await;
    assert!(!err);
    assert_eq!(desc["runtime"], "node");
    assert_eq!(desc["env"]["API_KEY"], "<redacted>");

    // 6. oxidepm_logs (asserts follow: false and ANSI/control sanitization)
    let (logs, err) = call_tool(
        &mut server,
        "oxidepm_logs",
        json!({ "app": "api", "lines": 50, "stream": "stdout" }),
    )
    .await;
    assert!(!err);
    assert_eq!(logs["untrusted_app_logs"], true);
    assert_eq!(logs["scrubbed_by_daemon"], true);
    assert_eq!(logs["line_count"], 2);
    assert_eq!(logs["lines"][0], "ready on port 3000");
    assert_eq!(logs["lines"][1], "token=<redacted> cleanline");
    let last_logs_req = daemon
        .recorded_requests()
        .into_iter()
        .rev()
        .find(|r| r["type"] == "logs")
        .unwrap();
    assert_eq!(last_logs_req["follow"], false);
    assert_eq!(last_logs_req["stdout"], true);
    assert_eq!(last_logs_req["stderr"], false);

    // 7. oxidepm_reap_list
    let (reap, err) = call_tool(&mut server, "oxidepm_reap_list", json!({})).await;
    assert!(!err);
    assert_eq!(reap["list"], true);
    assert_eq!(reap["count"], 0);

    // 8. oxidepm_adapter_list
    let (alist, err) = call_tool(
        &mut server,
        "oxidepm_adapter_list",
        json!({ "enabled_only": true }),
    )
    .await;
    assert!(!err);
    assert_eq!(alist["count"], 2);

    // 9. oxidepm_adapter_info
    let (ainfo, err) = call_tool(
        &mut server,
        "oxidepm_adapter_info",
        json!({ "name": "mcp" }),
    )
    .await;
    assert!(!err);
    assert_eq!(ainfo["manifest"]["ai_driven"], true);
    assert_eq!(ainfo["enforced"]["allow_unenforced"], false);

    // 10. oxidepm_adapter_check
    let (acheck, err) = call_tool(&mut server, "oxidepm_adapter_check", json!({})).await;
    assert!(!err);
    assert_eq!(acheck["checked_count"], 3);
    assert_eq!(acheck["summary"]["ok"], 1); // mcp is clean (pinned is Info)
    assert_eq!(acheck["summary"]["warn"], 2); // runtime-node (disabled w/ dependent apps) + sentinel (admission + live logs)

    // 11. oxidepm_adapter_propose (self-removal, security adapter, runtime deps, rollback, import)
    let (prop_mcp, err) = call_tool(
        &mut server,
        "oxidepm_adapter_propose",
        json!({ "action": "remove", "name": "mcp", "purge": true, "purpose": "Test self removal" }),
    )
    .await;
    assert!(!err);
    assert_eq!(prop_mcp["approval"]["id"], APPROVAL_ID);
    let warnings = prop_mcp["preflight_warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|w| w.as_str().unwrap().contains("mcp")));
    assert!(warnings
        .iter()
        .any(|w| w.as_str().unwrap().contains("purge=true")));
    assert!(prop_mcp["human_steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s == "oxidepm adapter remove mcp --purge"));
    // Verify approval.request had NO handler and an audit_note was recorded
    let last_apr = daemon
        .recorded_requests()
        .into_iter()
        .rev()
        .find(|r| r["type"] == "approval.request")
        .unwrap();
    assert!(last_apr.get("handler").is_none());
    assert_eq!(last_apr["kind"], "adapter.remove");
    assert_eq!(last_apr["subject_sha256"].as_str().unwrap().len(), 64);
    assert!(!daemon.recorded_notes().is_empty());

    // Propose disabling security adapter sentinel
    let (prop_sec, err) = call_tool(
        &mut server,
        "oxidepm_adapter_propose",
        json!({ "action": "disable", "name": "sentinel", "purpose": "Maintenance window" }),
    )
    .await;
    assert!(!err);
    assert!(prop_sec["preflight_warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap().contains("security/guardrail")));

    // Propose removing runtime-node warns about dependent apps api and api-0
    let (prop_rt, err) = call_tool(
        &mut server,
        "oxidepm_adapter_propose",
        json!({ "action": "remove", "name": "runtime-node", "purpose": "Retire node" }),
    )
    .await;
    assert!(!err);
    assert!(prop_rt["preflight_warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap().contains("api")));

    // Propose rollback fails cleanly when prev_version is None, succeeds when Some
    let (prop_rb_fail, err) = call_tool(
        &mut server,
        "oxidepm_adapter_propose",
        json!({ "action": "rollback", "name": "mcp", "purpose": "Rollback test" }),
    )
    .await;
    assert!(err);
    assert_eq!(prop_rb_fail["error"]["code"], "E_NO_PREVIOUS_VERSION");

    let (prop_rb_ok, err) = call_tool(
        &mut server,
        "oxidepm_adapter_propose",
        json!({ "action": "rollback", "name": "runtime-node", "purpose": "Rollback node" }),
    )
    .await;
    assert!(!err);
    assert_eq!(prop_rb_ok["preflight_context"]["prev_version"], "0.4.0");

    // Propose enable on disabled pure-class runtime-node recommends --yes
    let (prop_en, err) = call_tool(
        &mut server,
        "oxidepm_adapter_propose",
        json!({ "action": "enable", "name": "runtime-node", "purpose": "Enable node" }),
    )
    .await;
    assert!(!err);
    assert!(prop_en["human_steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s == "oxidepm adapter enable runtime-node --yes"));

    // Shell metacharacters in source are rejected with -32602
    let bad_source = server
        .handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 77,
                "method": "tools/call",
                "params": {
                    "name": "oxidepm_adapter_propose",
                    "arguments": {
                        "action": "import",
                        "name": "watch",
                        "source": "watch;rm -rf /",
                        "purpose": "bad source"
                    }
                }
            })
            .to_string(),
        )
        .await
        .unwrap();
    assert_eq!(bad_source["error"]["code"], ERR_INVALID_PARAMS);

    // 12. oxidepm_approval_request
    let (apr_req, err) = call_tool(
        &mut server,
        "oxidepm_approval_request",
        json!({
            "kind": "process.restart",
            "subject": "restart api",
            "purpose": "Apply new config",
            "ttl_secs": 300
        }),
    )
    .await;
    assert!(!err);
    assert_eq!(apr_req["approval"]["id"], APPROVAL_ID);

    // 13. oxidepm_approval_list
    let (apr_list, err) = call_tool(
        &mut server,
        "oxidepm_approval_list",
        json!({ "state": "pending", "offset": 0 }),
    )
    .await;
    assert!(!err);
    assert_eq!(apr_list["approvals"].as_array().unwrap().len(), 1);
    let last_list_req = daemon
        .recorded_requests()
        .into_iter()
        .rev()
        .find(|r| r["type"] == "approval.list")
        .unwrap();
    assert!(last_list_req.get("handled_by_me").is_none());

    // 14. oxidepm_approval_show
    let (apr_show, err) = call_tool(
        &mut server,
        "oxidepm_approval_show",
        json!({ "id": APPROVAL_ID }),
    )
    .await;
    assert!(!err);
    assert_eq!(apr_show["approval"]["id"], APPROVAL_ID);

    // 15. oxidepm_approval_cancel
    let (apr_cancel, err) = call_tool(
        &mut server,
        "oxidepm_approval_cancel",
        json!({ "id": APPROVAL_ID }),
    )
    .await;
    assert!(!err);
    assert_eq!(apr_cancel["approval"]["state"], "cancelled");

    // Daemon transport error maps cleanly to isError: true
    daemon.override_handler(|req| {
        if req["type"] == "reap" {
            Some(Err(DaemonError::new(
                Some("E_TIMEOUT"),
                "the daemon did not answer in time",
            )))
        } else {
            None
        }
    });
    let (reap_err, err) = call_tool(&mut server, "oxidepm_reap_list", json!({})).await;
    assert!(err);
    assert_eq!(reap_err["error"]["code"], "E_TIMEOUT");
}

#[tokio::test]
async fn all_resources_and_templates_read_and_handle_missing_uris() {
    let daemon = FakeDaemon::new();
    let mut server = initialized_server(daemon).await;

    let res_list = server
        .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#)
        .await
        .unwrap();
    assert_eq!(res_list["result"]["resources"].as_array().unwrap().len(), 4);

    let tpl_list = server
        .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"resources/templates/list"}"#)
        .await
        .unwrap();
    assert_eq!(
        tpl_list["result"]["resourceTemplates"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    for uri in [
        "oxidepm://daemon/status",
        "oxidepm://apps",
        "oxidepm://adapters",
        "oxidepm://doctor",
        "oxidepm://apps/api",
        "oxidepm://adapters/mcp",
    ] {
        let resp = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": uri,
                    "method": "resources/read",
                    "params": { "uri": uri }
                })
                .to_string(),
            )
            .await
            .unwrap();
        let content = &resp["result"]["contents"][0];
        assert_eq!(content["uri"], uri);
        assert_eq!(content["mimeType"], "application/json");
        let parsed: Value = serde_json::from_str(content["text"].as_str().unwrap()).unwrap();
        assert!(parsed.is_object(), "expected JSON object for {uri}");
    }

    // Missing app/adapter or unknown URI returns -32002
    for missing_uri in [
        "oxidepm://apps/missing",
        "oxidepm://adapters/nonexistent",
        "oxidepm://unknown/thing",
    ] {
        let resp = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 404,
                    "method": "resources/read",
                    "params": { "uri": missing_uri }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp["error"]["code"], ERR_RESOURCE_NOT_FOUND,
            "expected -32002 for {missing_uri}, got {resp}"
        );
    }
}

#[test]
fn sanitize_log_line_strips_ansi_osc_and_bidi_controls() {
    let raw = "\x1b[1;31mERR\x1b[0m \x1b]0;title\x07ok\tvalue\u{202e}!\x00";
    assert_eq!(sanitize_log_line(raw), "ERR ok value!");
}

#[tokio::test]
async fn audit_tail_and_verify_tools_validate_and_forward_filters() {
    let daemon = FakeDaemon::new();
    let mut server = initialized_server(Arc::clone(&daemon)).await;

    // 1. Tail with filters and security: true
    let (tail, err) = call_tool(
        &mut server,
        "oxidepm_audit_tail",
        json!({
            "limit": 10,
            "app": "api",
            "actor": "adapter:mcp",
            "op": "status",
            "since": "2026-12-06T00:00:00Z",
            "security": true
        }),
    )
    .await;
    assert!(!err);
    assert_eq!(tail["file"], "audit-security.jsonl");
    assert_eq!(tail["security"], true);
    assert_eq!(tail["count"], 1);
    assert_eq!(tail["matched"], 5);
    assert_eq!(tail["truncated"], true);

    let last_tail = daemon
        .recorded_requests()
        .into_iter()
        .rev()
        .find(|r| r["type"] == "audit.tail")
        .unwrap();
    assert_eq!(last_tail["limit"], 10);
    assert_eq!(last_tail["app"], "api");
    assert_eq!(last_tail["actor"], "adapter:mcp");
    assert_eq!(last_tail["op"], "status");
    assert_eq!(last_tail["since"], "2026-12-06T00:00:00Z");
    assert_eq!(last_tail["security"], true);

    // Default call omits security when false
    let (tail_default, err) = call_tool(&mut server, "oxidepm_audit_tail", json!({})).await;
    assert!(!err);
    assert_eq!(tail_default["file"], "audit.jsonl");
    let last_tail = daemon
        .recorded_requests()
        .into_iter()
        .rev()
        .find(|r| r["type"] == "audit.tail")
        .unwrap();
    assert!(last_tail.get("security").is_none());

    // 2. Verify with expect_head
    let (ver, err) = call_tool(
        &mut server,
        "oxidepm_audit_verify",
        json!({ "expect_head": "0123456789ABCDEF" }),
    )
    .await;
    assert!(!err);
    assert_eq!(ver["ok"], true);
    assert_eq!(ver["file"], "audit.jsonl");
    assert_eq!(ver["checkpoint"]["line"], 2);
    let last_ver = daemon
        .recorded_requests()
        .into_iter()
        .rev()
        .find(|r| r["type"] == "audit.verify")
        .unwrap();
    assert_eq!(last_ver["expect_head"], "0123456789abcdef");
    assert!(last_ver.get("security").is_none());

    // 3. Invalid parameters return -32602
    for (tool, bad_args) in [
        ("oxidepm_audit_tail", json!({ "limit": 0 })),
        ("oxidepm_audit_tail", json!({ "limit": 501 })),
        ("oxidepm_audit_tail", json!({ "since": "not-a-timestamp" })),
        ("oxidepm_audit_tail", json!({ "app": "bad\nname" })),
        ("oxidepm_audit_verify", json!({ "expect_head": "short" })),
        (
            "oxidepm_audit_verify",
            json!({ "expect_head": "zzzzzzzzzzzz" }),
        ),
    ] {
        let resp = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 90,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": bad_args }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp["error"]["code"], ERR_INVALID_PARAMS,
            "expected -32602 for {tool} with {bad_args}, got {resp}"
        );
    }
}

#[tokio::test]
async fn audit_tools_and_doctor_handle_older_daemon_without_audit_read() {
    let daemon = FakeDaemon::new();
    *daemon.supports_audit_read.lock().unwrap() = false;
    let mut server = initialized_server(Arc::clone(&daemon)).await;

    let (tail, err) = call_tool(&mut server, "oxidepm_audit_tail", json!({})).await;
    assert!(err);
    assert_eq!(tail["error"]["code"], "E_UNSUPPORTED");

    let (ver, err) = call_tool(&mut server, "oxidepm_audit_verify", json!({})).await;
    assert!(err);
    assert_eq!(ver["error"]["code"], "E_UNSUPPORTED");

    // Doctor degrades gracefully without failing health when daemon lacks audit-read
    let (doc, err) = call_tool(&mut server, "oxidepm_doctor", json!({})).await;
    assert!(!err);
    assert_eq!(doc["healthy"], true);
    assert_eq!(doc["audit"]["verification"]["available"], false);
}

#[tokio::test]
async fn doctor_marks_unhealthy_when_audit_chain_verification_breaks() {
    let daemon = FakeDaemon::new();
    daemon.override_handler(|req| {
        if req["type"] == "audit.verify" && !req["security"].as_bool().unwrap_or(false) {
            Some(Ok(json!({
                "type": "audit_verified",
                "file": "audit.jsonl",
                "ok": false,
                "files_checked": 1,
                "lines": 5,
                "first_ts": "2026-12-06T00:00:00Z",
                "last_ts": "2026-12-06T00:01:00Z",
                "head": null,
                "break": {
                    "file": "audit.jsonl",
                    "line": 3,
                    "seq": 3,
                    "reason": "previous hash mismatch"
                },
                "window_starts_after_rotation": false,
                "torn_writes": [],
                "torn_writes_more": 0,
                "checkpoint": null,
                "checkpoint_outside_window": false
            })))
        } else {
            None
        }
    });

    let mut server = initialized_server(daemon).await;
    let (doc, err) = call_tool(&mut server, "oxidepm_doctor", json!({})).await;
    assert!(!err);
    assert_eq!(doc["healthy"], false);
    assert_eq!(doc["audit"]["verification"]["main"]["ok"], false);
    assert_eq!(doc["audit"]["verification"]["main"]["break"]["line"], 3);
    assert!(doc["recommendations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r.as_str().unwrap().contains("oxidepm audit --verify")));
}

#[allow(dead_code)]
mod timestamp_cases {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
    ));
}

#[test]
fn audit_tail_since_reads_with_the_strict_rfc3339_profile() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let daemon = FakeDaemon::new();
    let server = std::cell::RefCell::new(rt.block_on(initialized_server(Arc::clone(&daemon))));

    let accepts = |raw: &str| -> bool {
        let val = rt
            .block_on(
                server.borrow_mut().handle_line(
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 91,
                        "method": "tools/call",
                        "params": {
                            "name": "oxidepm_audit_tail",
                            "arguments": { "since": raw }
                        }
                    })
                    .to_string(),
                ),
            )
            .unwrap();
        if let Some(err) = val.get("error") {
            assert_eq!(err["code"], -32602, "raw={raw:?} resp={val}");
            return false;
        }
        let last_tail = daemon
            .recorded_requests()
            .into_iter()
            .rev()
            .find(|r| r["type"] == "audit.tail")
            .unwrap();
        assert_eq!(last_tail["since"], raw);
        true
    };

    timestamp_cases::check_timestamp_acceptance(timestamp_cases::Profile::Strict, accepts);
}

#[tokio::test]
async fn adapter_propose_validates_source_tokens_and_emits_sha256_for_urls_and_paths() {
    let daemon = FakeDaemon::new();
    let mut server = initialized_server(daemon).await;

    for bad_source in [
        "--enable",
        "-x",
        "other-adapter",
        "http://example.com/watch.tar.gz",
        "file:///tmp/watch.tar.gz",
        "https://",
        "https:///path",
    ] {
        let resp = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 201,
                    "method": "tools/call",
                    "params": {
                        "name": "oxidepm_adapter_propose",
                        "arguments": {
                            "action": "import",
                            "name": "watch",
                            "source": bad_source,
                            "purpose": "Test source validation"
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp["error"]["code"], ERR_INVALID_PARAMS,
            "source={bad_source:?} resp={resp}"
        );
    }

    for (source, expected_cmd) in [
        ("bundled", "oxidepm adapter import --bundled watch"),
        ("watch", "oxidepm adapter import watch"),
        (
            "https://example.com/releases/download/v1/watch-bundle",
            "oxidepm adapter import --sha256 <expected-sha256> -- https://example.com/releases/download/v1/watch-bundle",
        ),
        (
            "/srv/adapters/watch.tar.gz",
            "oxidepm adapter import --sha256 <expected-sha256> -- /srv/adapters/watch.tar.gz",
        ),
        (
            "./watch.tar.gz",
            "oxidepm adapter import --sha256 <expected-sha256> -- ./watch.tar.gz",
        ),
    ] {
        let (prop, err) = call_tool(
            &mut server,
            "oxidepm_adapter_propose",
            json!({
                "action": "import",
                "name": "watch",
                "source": source,
                "purpose": "Install watch adapter"
            }),
        )
        .await;
        assert!(!err, "source={source:?} prop={prop}");
        assert!(
            prop["human_steps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s == expected_cmd),
            "source={source:?} expected={expected_cmd:?} steps={:?}",
            prop["human_steps"]
        );
    }
}

#[tokio::test]
async fn doctor_marks_unhealthy_when_audit_verify_errors_or_audit_lost_nonzero() {
    // Case A: audit.verify fails with an RPC error
    let daemon_err = FakeDaemon::new();
    daemon_err.override_handler(|req| {
        if req["type"] == "audit.verify" {
            Some(Err(DaemonError::new(
                Some("E_INTERNAL"),
                "audit file unreadable",
            )))
        } else {
            None
        }
    });
    let mut server_err = initialized_server(daemon_err).await;
    let (doc_err, is_err) = call_tool(&mut server_err, "oxidepm_doctor", json!({})).await;
    assert!(!is_err);
    assert_eq!(doc_err["healthy"], false, "{doc_err}");
    let summary_err = doc_err["summary"].as_str().unwrap();
    assert!(!summary_err.contains("audit ok"), "{summary_err}");
    assert!(
        summary_err.contains("audit verification failed"),
        "{summary_err}"
    );

    // Case B: daemon status reports audit == "ok" but audit_lost > 0
    let daemon_lost = FakeDaemon::new();
    daemon_lost.override_handler(|req| {
        if req["type"] == "daemon_status" {
            Some(Ok(json!({
                "type": "daemon_status",
                "audit": "ok",
                "audit_lost": 3,
                "agent_socket": true,
                "sandbox": {
                    "cgroup_delegated": true,
                    "landlock_abi": 8,
                    "landlock_unix_connect": true,
                    "launcher": true,
                    "no_new_privs": true,
                    "ptrace_scope": 1,
                    "seccomp": true,
                    "summary": "Landlock ABI 8, seccomp"
                },
                "warnings": []
            })))
        } else {
            None
        }
    });
    let mut server_lost = initialized_server(daemon_lost).await;
    let (doc_lost, is_err) = call_tool(&mut server_lost, "oxidepm_doctor", json!({})).await;
    assert!(!is_err);
    assert_eq!(doc_lost["healthy"], false, "{doc_lost}");
    let summary_lost = doc_lost["summary"].as_str().unwrap();
    assert!(!summary_lost.contains("audit ok"), "{summary_lost}");
    assert!(
        summary_lost.contains("audit event(s) lost"),
        "{summary_lost}"
    );
}
