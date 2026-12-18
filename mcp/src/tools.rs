//! MCP tool definitions, argument validation, and daemon request orchestration.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use oxidepm_adapter_kit::scrub::{clean_line, digest_hex};
use oxidepm_core::approval::{valid_id, ApprovalState};
use serde_json::{json, Map, Value};

use crate::check::{
    audit_adapter, dependent_apps_for_manifest, is_safe_source_token, is_security_adapter,
    is_valid_adapter_name, parse_manifest, summarize_manifest, AdapterAudit, AdapterRecord,
    AppRuntimeRef,
};
use crate::daemon::{check_response, Daemon, DaemonError};

/// Outcome of calling an MCP tool.
#[derive(Debug, Clone)]
pub enum ToolOutcome {
    /// Protocol-level error (JSON-RPC `-32602` invalid params or unknown tool).
    InvalidParams(String),
    /// Structured MCP tool result (`content: [{ type: "text", text }], isError`).
    Result { payload: Value, is_error: bool },
}

impl ToolOutcome {
    pub fn ok(payload: Value) -> Self {
        Self::Result {
            payload,
            is_error: false,
        }
    }

    pub fn tool_error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Result {
            payload: json!({
                "error": {
                    "code": code.into(),
                    "message": message.into(),
                }
            }),
            is_error: true,
        }
    }

    pub fn from_daemon_err(err: DaemonError) -> Self {
        Self::tool_error(
            err.code.unwrap_or_else(|| "E_DAEMON_ERROR".to_string()),
            err.message,
        )
    }

    /// Encode as an MCP `tools/call` result object.
    pub fn into_mcp_result(self) -> Result<Value, String> {
        match self {
            Self::InvalidParams(msg) => Err(msg),
            Self::Result { payload, is_error } => {
                let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
                Ok(json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": is_error,
                }))
            }
        }
    }
}

/// Internal error used by shared fetch helpers consumed by both tools and resources.
#[derive(Debug, Clone)]
pub struct FetchError {
    pub code: String,
    pub message: String,
}

impl FetchError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn is_not_found(&self) -> bool {
        matches!(
            self.code.as_str(),
            "E_APP_NOT_FOUND" | "E_ADAPTER_NOT_FOUND" | "E_NOT_FOUND"
        )
    }
}

impl From<DaemonError> for FetchError {
    fn from(err: DaemonError) -> Self {
        Self {
            code: err.code.unwrap_or_else(|| "E_DAEMON_ERROR".to_string()),
            message: err.message,
        }
    }
}

async fn daemon_rpc(daemon: &dyn Daemon, req: Value) -> Result<Value, FetchError> {
    let raw = daemon.call(req).await?;
    check_response(raw).map_err(|(code, message)| FetchError::new(code, message))
}

fn read_only_annotations() -> Value {
    json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false,
    })
}

fn proposal_annotations(idempotent: bool) -> Value {
    json!({
        "readOnlyHint": false,
        "destructiveHint": false,
        "idempotentHint": idempotent,
        "openWorldHint": false,
    })
}

/// Return the full catalog of MCP tool descriptors for `tools/list`.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "oxidepm_daemon_status",
            "description": "Inspect OxidePM daemon version, PID, uptime, phase, features, audit health, agent socket state, sandbox capabilities, adapter summary, and warnings.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_doctor",
            "description": "Run a holistic read-only health and security check across the OxidePM daemon, sandbox, audit log, managed apps, orphan survivors, and installed adapters.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_status",
            "description": "List managed OxidePM processes merged with live CPU, memory, process tree counts, output freshness, holds, health, and policy markers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Filter by exact app name." },
                    "tag": { "type": "string", "description": "Filter by app tag (with or without leading @)." },
                    "state": { "type": "string", "description": "Filter by app state (e.g. running, stopped, errored, backoff, unhealthy)." },
                },
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_show",
            "description": "Show detailed redacted configuration and runtime state for a single OxidePM app by name or numeric ID. Environment values and scripts remain redacted.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": { "type": "string", "description": "App name or numeric app ID." },
                },
                "required": ["app"],
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_describe",
            "description": "Show the resolved command, arguments, working directory, runtime, redacted environment keys, and reload spec for a registered OxidePM app.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": { "type": "string", "description": "App name or numeric app ID." },
                },
                "required": ["app"],
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_logs",
            "description": "Read recent scrubbed stdout/stderr log lines for a registered OxidePM app (non-following snapshot, 1 to 2000 lines).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": { "type": "string", "description": "App name or numeric app ID." },
                    "lines": { "type": "integer", "minimum": 1, "maximum": 2000, "default": 100, "description": "Number of recent log lines to return (1..=2000, default 100)." },
                    "stream": { "type": "string", "enum": ["both", "stdout", "stderr"], "default": "both", "description": "Which output stream to read." },
                },
                "required": ["app"],
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_reap_list",
            "description": "List recorded orphan/survivor job groups without signalling or terminating any process.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": { "type": "string", "description": "Optional app name or numeric ID; omit to list across all apps." },
                },
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_adapter_list",
            "description": "List installed OxidePM adapters with parsed manifest summary, trust, state, crash/strike counters, and yank status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled_only": { "type": "boolean", "description": "Only return enabled adapters when true." },
                    "state": { "type": "string", "description": "Filter by adapter state (e.g. ready, stopped, disabled, failed)." },
                },
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_adapter_info",
            "description": "Inspect one installed OxidePM adapter including its parsed manifest, active permission grant, and OS sandbox enforcement report.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Installed adapter name." },
                },
                "required": ["name"],
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_adapter_check",
            "description": "Audit installed OxidePM adapters (or one named adapter) for failed/degraded states, yanked versions, crashes/strikes, missing sandbox enforcement, high-privilege grants, and runtime dependencies.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Optional adapter name; omit to audit all installed adapters." },
                },
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_adapter_propose",
            "description": "Validate a proposed adapter lifecycle change (import, enable, disable, remove, rollback) against live daemon state, file a digest-bound Approval Inbox request, and return exact human CLI commands to approve and execute it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["import", "enable", "disable", "remove", "rollback"], "description": "Adapter lifecycle action to propose." },
                    "name": { "type": "string", "description": "Target adapter name (lowercase letters, digits, hyphens)." },
                    "source": { "type": "string", "description": "Optional source for import: 'bundled', catalog name, or local archive path." },
                    "purge": { "type": "boolean", "description": "For remove only: propose deleting the adapter state directory as well." },
                    "purpose": { "type": "string", "description": "Single-line reason shown to the human operator in the Approval Inbox." },
                    "ttl_secs": { "type": "integer", "minimum": 60, "maximum": 86400, "default": 900, "description": "Approval request TTL in seconds (default 900; daemon enforces its configured ceiling, up to 3600)." },
                },
                "required": ["action", "name", "purpose"],
                "additionalProperties": false,
            },
            "annotations": proposal_annotations(false),
        }),
        json!({
            "name": "oxidepm_approval_request",
            "description": "Submit a general approval request to the human Approval Inbox for a change that requires human execution (such as a process restart, config update, or deploy).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "description": "Approval kind matching ^[a-z0-9._-]{1,32}$ (e.g. process.restart)." },
                    "subject": { "type": "string", "description": "Single-line subject (1..=256 chars, not '*')." },
                    "purpose": { "type": "string", "description": "Single-line purpose (1..=512 chars)." },
                    "subject_sha256": { "type": "string", "description": "Optional 64-character hex SHA-256 binding digest." },
                    "ttl_secs": { "type": "integer", "minimum": 1, "maximum": 86400, "description": "Optional TTL in seconds (daemon enforces its configured ceiling, up to 3600)." },
                },
                "required": ["kind", "subject", "purpose"],
                "additionalProperties": false,
            },
            "annotations": proposal_annotations(false),
        }),
        json!({
            "name": "oxidepm_approval_list",
            "description": "List approvals owned by adapter:mcp (or addressed to handler mcp).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "state": { "type": "string", "enum": ["pending", "approved", "denied", "expired", "cancelled", "consumed"], "description": "Optional approval state filter." },
                    "offset": { "type": "integer", "minimum": 0, "description": "Pagination offset (default 0)." },
                    "handled_by_me": { "type": "boolean", "description": "Only list approvals addressed to handler mcp when true." },
                },
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_approval_show",
            "description": "Show one approval entry owned by adapter:mcp by its apr_<32 hex> identifier.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Approval ID (apr_<32 lowercase hex>)." },
                },
                "required": ["id"],
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_approval_cancel",
            "description": "Cancel a pending approval request owned by adapter:mcp.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Approval ID (apr_<32 lowercase hex>)." },
                },
                "required": ["id"],
                "additionalProperties": false,
            },
            "annotations": proposal_annotations(true),
        }),
        json!({
            "name": "oxidepm_audit_tail",
            "description": "Read recent bounded entries from the OxidePM audit log (or security audit log) via the daemon, with optional app, actor, operation, and RFC 3339 timestamp filters.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50, "description": "Maximum number of matching audit records to return (1..=500, default 50)." },
                    "app": { "type": "string", "description": "Filter by exact app name (1..=64 chars)." },
                    "actor": { "type": "string", "description": "Filter by actor ('class:label', 'class', or 'label'; 1..=64 chars)." },
                    "op": { "type": "string", "description": "Filter by operation name (1..=64 chars)." },
                    "since": { "type": "string", "description": "Filter records at or after this RFC 3339 timestamp." },
                    "security": { "type": "boolean", "default": false, "description": "Read audit-security.jsonl instead of audit.jsonl when true." },
                },
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
        json!({
            "name": "oxidepm_audit_verify",
            "description": "Verify the hash chain integrity of the retained OxidePM audit log (or security audit log) via the daemon, reporting checked files, record counts, chain breaks, torn writes, and optional checkpoint lookup.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "security": { "type": "boolean", "default": false, "description": "Verify audit-security.jsonl instead of audit.jsonl when true." },
                    "expect_head": { "type": "string", "description": "Optional expected chain hash prefix (12 to 32 hex digits) to locate as a checkpoint." },
                },
                "additionalProperties": false,
            },
            "annotations": read_only_annotations(),
        }),
    ]
}

// ---- Validation helpers -----------------------------------------------------------------------

fn ensure_known_keys(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unknown parameter '{key}'"));
        }
    }
    Ok(())
}

fn has_forbidden_chars(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
    })
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    let val = args
        .get(key)
        .ok_or_else(|| format!("missing required parameter '{key}'"))?;
    val.as_str()
        .ok_or_else(|| format!("parameter '{key}' must be a string"))
}

fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("parameter '{key}' must be a string")),
    }
}

fn opt_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("parameter '{key}' must be a boolean")),
    }
}

fn opt_u64(args: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| format!("parameter '{key}' must be a non-negative integer"))
            .map(Some),
        Some(_) => Err(format!("parameter '{key}' must be an integer")),
    }
}

/// Convert a single-app target string (app name or numeric ID) into a wire `Selector`.
pub fn parse_single_app_selector(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        return Err("app must be a non-empty name or numeric ID without surrounding spaces".into());
    }
    if has_forbidden_chars(trimmed) {
        return Err("app contains control characters".into());
    }
    if trimmed.eq_ignore_ascii_case("all") || trimmed.starts_with('@') {
        return Err("app must name a single app or numeric ID, not 'all' or a @tag".into());
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let id = trimmed
            .parse::<u32>()
            .map_err(|_| "app numeric ID is out of range".to_string())?;
        return Ok(json!({ "by": "id", "value": id }));
    }
    if !oxidepm_core::validate_app_name(trimmed) {
        return Err(format!("invalid app name '{trimmed}'"));
    }
    Ok(json!({ "by": "name", "value": trimmed }))
}

fn validate_approval_kind(kind: &str) -> Result<(), String> {
    if kind.is_empty()
        || kind.len() > 32
        || !kind
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
    {
        return Err("kind must match ^[a-z0-9._-]{1,32}$".into());
    }
    Ok(())
}

fn validate_single_line(field: &str, text: &str, max_chars: usize) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if has_forbidden_chars(text) {
        return Err(format!(
            "{field} must be single-line without control characters"
        ));
    }
    if text.chars().count() > max_chars {
        return Err(format!("{field} exceeds {max_chars} characters"));
    }
    Ok(())
}

/// Strip ANSI escape sequences and unsafe control/directional characters from one log line.
pub fn sanitize_log_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\t' {
            out.push(' ');
            continue;
        }
        if ch.is_control()
            || matches!(
                ch,
                '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
        {
            continue;
        }
        out.push(ch);
    }
    out
}

fn parse_json_or_raw(raw: Option<&str>) -> Value {
    match raw {
        None => Value::Null,
        Some(text) => {
            serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
        }
    }
}

// ---- Shared fetch functions (used by tools AND resources) -------------------------------------

pub async fn fetch_daemon_status(daemon: &dyn Daemon) -> Result<Value, FetchError> {
    let hello = daemon_rpc(daemon, json!({ "type": "hello", "client": "oxidepm-mcp" })).await?;
    let ds = daemon_rpc(daemon, json!({ "type": "daemon_status" })).await?;

    Ok(json!({
        "daemon_version": hello.get("daemon_version").cloned().unwrap_or(Value::Null),
        "pid": hello.get("pid").cloned().unwrap_or(Value::Null),
        "started_at": hello.get("started_at").cloned().unwrap_or(Value::Null),
        "phase": hello.get("phase").cloned().unwrap_or(Value::Null),
        "protocol_min": hello.get("protocol_min").cloned().unwrap_or(Value::Null),
        "protocol_max": hello.get("protocol_max").cloned().unwrap_or(Value::Null),
        "features": hello.get("features").cloned().unwrap_or_else(|| json!([])),
        "audit": ds.get("audit").cloned().unwrap_or(Value::Null),
        "audit_lost": ds.get("audit_lost").cloned().unwrap_or_else(|| json!(0)),
        "agent_socket": ds.get("agent_socket").cloned().unwrap_or(Value::Bool(false)),
        "sandbox": ds.get("sandbox").cloned().unwrap_or(Value::Null),
        "adapters": ds.get("adapters").cloned().unwrap_or_else(|| json!([])),
        "warnings": ds.get("warnings").cloned().unwrap_or_else(|| json!([])),
    }))
}

pub async fn fetch_apps_merged(
    daemon: &dyn Daemon,
    name_filter: Option<&str>,
    tag_filter: Option<&str>,
    state_filter: Option<&str>,
) -> Result<Value, FetchError> {
    let status = daemon_rpc(daemon, json!({ "type": "status" })).await?;
    let snapshot = daemon_rpc(daemon, json!({ "type": "status_snapshot" })).await?;

    let status_apps = status
        .get("apps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let snap_apps = snapshot
        .get("apps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut snap_by_id: HashMap<u64, Value> = HashMap::new();
    for entry in snap_apps {
        if let Some(id) = entry.get("id").and_then(Value::as_u64) {
            snap_by_id.insert(id, entry);
        }
    }

    // Collect cluster parents (`instances > 1` and `instance_id == null`).
    let mut cluster_parents: BTreeSet<String> = BTreeSet::new();
    for entry in &status_apps {
        let spec = &entry["spec"];
        let instances = spec["instances"].as_u64().unwrap_or(1);
        let is_instance = !spec["instance_id"].is_null();
        if instances > 1 && !is_instance {
            if let Some(n) = spec["name"].as_str() {
                cluster_parents.insert(n.to_string());
            }
        }
    }

    let normalized_tag = tag_filter.map(|t| t.strip_prefix('@').unwrap_or(t));
    let mut rows = Vec::new();

    for entry in status_apps {
        let spec = &entry["spec"];
        let run_state = &entry["state"];
        let id = spec["id"].as_u64().unwrap_or(0);
        let name = spec["name"].as_str().unwrap_or("").to_string();
        let snap = snap_by_id.get(&id);

        let state_str = snap
            .and_then(|s| s["state"].as_str())
            .or_else(|| run_state["status"].as_str())
            .unwrap_or("unknown")
            .to_string();

        let tags: Vec<String> = spec["tags"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        if let Some(want_name) = name_filter {
            if name != want_name {
                continue;
            }
        }
        if let Some(want_tag) = normalized_tag {
            if !tags.iter().any(|t| t == want_tag) {
                continue;
            }
        }
        if let Some(want_state) = state_filter {
            if !state_str.eq_ignore_ascii_case(want_state) {
                continue;
            }
        }

        let instances = spec["instances"].as_u64().unwrap_or(1);
        let instance_id = spec["instance_id"].as_u64();
        let cluster_parent = instance_id.and_then(|idx| {
            let suffix = format!("-{idx}");
            let prefix = name.strip_suffix(&suffix)?;
            cluster_parents.contains(prefix).then(|| prefix.to_string())
        });

        let tree = snap.map(|s| s["tree"].clone()).unwrap_or_else(|| {
            json!({
                "process_count": 0,
                "cpu_percent": run_state["cpu_percent"].as_f64().unwrap_or(0.0),
                "memory_bytes": run_state["memory_bytes"].as_u64().unwrap_or(0),
            })
        });

        let health = snap.map(|s| s["health"].clone()).unwrap_or_else(|| {
            json!({
                "healthy": run_state["healthy"].as_bool().unwrap_or(false),
                "last_check_at": run_state["last_health_check"].clone(),
                "failures": run_state["health_check_failures"].as_u64().unwrap_or(0),
            })
        });

        let last_exit = snap.map(|s| s["last_exit"].clone()).unwrap_or_else(|| {
            if run_state["last_exit_code"].is_null() && run_state["last_exit_signal"].is_null() {
                Value::Null
            } else {
                json!({
                    "code": run_state["last_exit_code"].clone(),
                    "signal": run_state["last_exit_signal"].clone(),
                })
            }
        });

        rows.push(json!({
            "id": id,
            "name": name,
            "mode": spec["mode"].clone(),
            "state": state_str,
            "desired": snap.map(|s| s["desired"].clone()).unwrap_or(Value::Null),
            "pid": snap.map(|s| s["pid"].clone()).unwrap_or_else(|| run_state["pid"].clone()),
            "restarts": snap.map(|s| s["restarts"].clone()).unwrap_or_else(|| run_state["restarts"].clone()),
            "tags": tags,
            "protected": spec["protected"].as_bool().unwrap_or(false),
            "ai_control": spec["ai_control"].as_bool().unwrap_or(false),
            "hold_reason": snap.map(|s| s["hold_reason"].clone()).unwrap_or(Value::Null),
            "hold_until": snap.map(|s| s["hold_until"].clone()).unwrap_or(Value::Null),
            "wait_reason": snap.map(|s| s["wait_reason"].clone()).unwrap_or(Value::Null),
            "health": health,
            "last_exit": last_exit,
            "tree": tree,
            "seconds_since_output": snap.map(|s| s["seconds_since_output"].clone()).unwrap_or(Value::Null),
            "cluster_parent": cluster_parent,
            "instances": instances,
            "last_error": run_state["last_error"].clone(),
        }));
    }

    Ok(json!({
        "count": rows.len(),
        "apps": rows,
    }))
}

async fn fetch_app_runtime_refs(daemon: &dyn Daemon) -> Result<Vec<AppRuntimeRef>, FetchError> {
    let status = daemon_rpc(daemon, json!({ "type": "status" })).await?;
    let apps = status
        .get("apps")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|entry| {
                    let name = entry["spec"]["name"].as_str()?.to_string();
                    let mode = entry["spec"]["mode"].as_str().unwrap_or("cmd").to_string();
                    Some(AppRuntimeRef { name, mode })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(apps)
}

async fn fetch_adapter_records(daemon: &dyn Daemon) -> Result<Vec<AdapterRecord>, FetchError> {
    let resp = daemon_rpc(daemon, json!({ "type": "adapter", "op": "list" })).await?;
    let raw_list = resp
        .get("adapters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut records = Vec::with_capacity(raw_list.len());
    for item in raw_list {
        let rec: AdapterRecord = serde_json::from_value(item).map_err(|e| {
            FetchError::new("E_DECODE", format!("failed to parse adapter record: {e}"))
        })?;
        records.push(rec);
    }
    Ok(records)
}

pub async fn fetch_adapters_list(
    daemon: &dyn Daemon,
    enabled_only: Option<bool>,
    state_filter: Option<&str>,
) -> Result<Value, FetchError> {
    let records = fetch_adapter_records(daemon).await?;
    let mut out = Vec::new();
    for rec in records {
        if enabled_only == Some(true) && !rec.enabled {
            continue;
        }
        if let Some(want_state) = state_filter {
            if !rec.state.eq_ignore_ascii_case(want_state) {
                continue;
            }
        }
        out.push(json!({
            "name": rec.name,
            "kind": rec.kind,
            "version": rec.version,
            "summary": rec.summary,
            "manifest": summarize_manifest(&rec.manifest_json),
            "enabled": rec.enabled,
            "state": rec.state,
            "note": rec.note,
            "trust": rec.trust,
            "source": rec.source,
            "fingerprint": rec.fingerprint,
            "exe_sha256": rec.exe_sha256,
            "prev_version": rec.prev_version,
            "yanked": rec.yanked,
            "crashes": rec.crashes,
            "strikes": rec.strikes,
            "installed_at": rec.installed_at,
        }));
    }
    Ok(json!({
        "count": out.len(),
        "adapters": out,
    }))
}

pub async fn fetch_adapter_info_json(daemon: &dyn Daemon, name: &str) -> Result<Value, FetchError> {
    let resp = daemon_rpc(
        daemon,
        json!({ "type": "adapter", "op": "info", "name": name }),
    )
    .await?;
    let adapter = resp.get("adapter").cloned().unwrap_or(Value::Null);
    let manifest_parsed = parse_json_or_raw(adapter["manifest_json"].as_str());
    let grant_parsed = parse_json_or_raw(adapter["grant_json"].as_str());
    let enforced_parsed = parse_json_or_raw(adapter["enforced_json"].as_str());

    let mut obj = adapter.as_object().cloned().unwrap_or_default();
    obj.insert("manifest".to_string(), manifest_parsed);
    obj.insert("grant".to_string(), grant_parsed);
    obj.insert("enforced".to_string(), enforced_parsed);
    Ok(Value::Object(obj))
}

pub async fn fetch_adapter_detail_with_audit(
    daemon: &dyn Daemon,
    name: &str,
) -> Result<Value, FetchError> {
    let resp = daemon_rpc(
        daemon,
        json!({ "type": "adapter", "op": "info", "name": name }),
    )
    .await?;
    let adapter_val = resp.get("adapter").cloned().unwrap_or(Value::Null);
    let record: AdapterRecord = serde_json::from_value(adapter_val.clone())
        .map_err(|e| FetchError::new("E_DECODE", format!("failed to parse adapter record: {e}")))?;
    let apps = fetch_app_runtime_refs(daemon).await?;
    let audit = audit_adapter(&record, &apps);

    let manifest_parsed = parse_json_or_raw(adapter_val["manifest_json"].as_str());
    let grant_parsed = parse_json_or_raw(adapter_val["grant_json"].as_str());
    let enforced_parsed = parse_json_or_raw(adapter_val["enforced_json"].as_str());
    let mut obj = adapter_val.as_object().cloned().unwrap_or_default();
    obj.insert("manifest".to_string(), manifest_parsed);
    obj.insert("grant".to_string(), grant_parsed);
    obj.insert("enforced".to_string(), enforced_parsed);

    Ok(json!({
        "adapter": Value::Object(obj),
        "audit": audit,
    }))
}

pub async fn fetch_app_detail(daemon: &dyn Daemon, selector: Value) -> Result<Value, FetchError> {
    let show = daemon_rpc(daemon, json!({ "type": "show", "selector": selector })).await?;
    let describe = daemon_rpc(daemon, json!({ "type": "describe", "selector": selector })).await?;
    Ok(json!({
        "app": show.get("app").cloned().unwrap_or(Value::Null),
        "describe": {
            "name": describe.get("name").cloned().unwrap_or(Value::Null),
            "command": describe.get("command").cloned().unwrap_or(Value::Null),
            "args": describe.get("args").cloned().unwrap_or_else(|| json!([])),
            "cwd": describe.get("cwd").cloned().unwrap_or(Value::Null),
            "runtime": describe.get("runtime").cloned().unwrap_or(Value::Null),
            "env": describe.get("env").cloned().unwrap_or_else(|| json!({})),
            "reload": describe.get("reload").cloned().unwrap_or(Value::Null),
        },
    }))
}

pub async fn fetch_doctor(daemon: &dyn Daemon) -> Result<Value, FetchError> {
    let daemon_info = fetch_daemon_status(daemon).await?;
    let apps_merged = fetch_apps_merged(daemon, None, None, None).await?;
    let adapter_records = fetch_adapter_records(daemon).await?;
    let reap = daemon_rpc(
        daemon,
        json!({ "type": "reap", "selector": { "by": "all" }, "list": true }),
    )
    .await?;

    let empty_vec = Vec::new();
    let app_rows = apps_merged["apps"].as_array().unwrap_or(&empty_vec);
    let mut by_state: BTreeMap<String, usize> = BTreeMap::new();
    let mut unhealthy_apps: Vec<Value> = Vec::new();
    let mut app_refs: Vec<AppRuntimeRef> = Vec::with_capacity(app_rows.len());

    let mut recommendations: Vec<String> = Vec::new();
    let mut seen_recs: BTreeSet<String> = BTreeSet::new();
    let mut add_rec = |rec: String| {
        if seen_recs.insert(rec.clone()) {
            recommendations.push(rec);
        }
    };

    for row in app_rows {
        let name = row["name"].as_str().unwrap_or("").to_string();
        let mode = row["mode"].as_str().unwrap_or("cmd").to_string();
        let state = row["state"].as_str().unwrap_or("unknown").to_string();
        *by_state.entry(state.clone()).or_insert(0) += 1;
        app_refs.push(AppRuntimeRef {
            name: name.clone(),
            mode,
        });

        let held = !row["hold_reason"].is_null();
        if matches!(state.as_str(), "errored" | "unhealthy" | "backoff") || held {
            unhealthy_apps.push(json!({
                "id": row["id"].clone(),
                "name": name,
                "state": state,
                "hold_reason": row["hold_reason"].clone(),
                "wait_reason": row["wait_reason"].clone(),
                "last_error": row["last_error"].clone(),
            }));
            if matches!(state.as_str(), "errored" | "unhealthy" | "backoff") {
                add_rec(format!("Inspect logs for '{name}' with oxidepm_logs"));
            }
            if held {
                add_rec(format!(
                    "Review hold on '{name}' or release at a terminal with: oxidepm release {name}"
                ));
            }
        }
    }

    let audits: Vec<AdapterAudit> = adapter_records
        .iter()
        .map(|rec| audit_adapter(rec, &app_refs))
        .collect();

    let mut adapters_failed = 0usize;
    let mut adapters_warned = 0usize;
    for audit in &audits {
        match audit.status.as_str() {
            "fail" => adapters_failed += 1,
            "warn" => adapters_warned += 1,
            _ => {}
        }
        for rec in &audit.recommendations {
            add_rec(rec.clone());
        }
    }

    let jobs = reap
        .get("jobs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let orphan_count = jobs.len();
    if orphan_count > 0 {
        add_rec(
            "Review recorded survivor job groups with oxidepm_reap_list or run: oxidepm reap all --list"
                .to_string(),
        );
    }

    let audit_status = daemon_info["audit"].as_str().unwrap_or("unknown");
    let audit_lost = daemon_info["audit_lost"].as_u64().unwrap_or(0);
    if audit_status != "ok" || audit_lost > 0 {
        add_rec("Check daemon audit log health with: oxidepm status --daemon".to_string());
    }

    let supports_audit_read = daemon_info["features"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|f| f.as_str() == Some("audit-read")));

    let mut audit_chain_broken = false;
    let mut audit_verify_failed = false;
    let audit_verification = if supports_audit_read {
        let mut main_summary = Value::Null;
        let mut security_summary = Value::Null;
        for (security, slot, cmd) in [
            (false, &mut main_summary, "oxidepm audit --verify"),
            (
                true,
                &mut security_summary,
                "oxidepm audit --verify --security",
            ),
        ] {
            let mut req = json!({ "type": "audit.verify" });
            if security {
                req["security"] = json!(true);
            }
            match daemon_rpc(daemon, req).await {
                Ok(v) => {
                    let ok = v["ok"].as_bool().unwrap_or(false);
                    let file = v["file"].as_str().unwrap_or("audit.jsonl");
                    let torn_count = v["torn_writes"].as_array().map_or(0, Vec::len);
                    let torn_more = v["torn_writes_more"].as_u64().unwrap_or(0);
                    if !ok {
                        audit_chain_broken = true;
                        add_rec(format!(
                            "Audit chain verification failed for {file}; inspect immediately with: {cmd}"
                        ));
                    } else if torn_count > 0 || torn_more > 0 {
                        add_rec(format!(
                            "Audit log {file} recorded torn write(s); review with: {cmd}"
                        ));
                    }
                    *slot = json!({
                        "file": v.get("file").cloned().unwrap_or(Value::Null),
                        "ok": ok,
                        "files_checked": v.get("files_checked").cloned().unwrap_or_else(|| json!(0)),
                        "lines": v.get("lines").cloned().unwrap_or_else(|| json!(0)),
                        "head": v.get("head").cloned().unwrap_or(Value::Null),
                        "break": v.get("break").cloned().unwrap_or(Value::Null),
                        "window_starts_after_rotation": v.get("window_starts_after_rotation").cloned().unwrap_or(Value::Bool(false)),
                        "torn_writes_count": torn_count,
                        "torn_writes_more": torn_more,
                    });
                }
                Err(err) => {
                    audit_verify_failed = true;
                    add_rec(format!(
                        "Could not verify audit chain via daemon ({}); run: {cmd}",
                        err.code
                    ));
                    *slot = json!({
                        "error": {
                            "code": err.code,
                            "message": err.message,
                        }
                    });
                }
            }
        }
        json!({
            "available": true,
            "main": main_summary,
            "security": security_summary,
        })
    } else {
        json!({
            "available": false,
            "note": "Connected daemon does not advertise the 'audit-read' feature; run 'oxidepm audit --verify' locally.",
        })
    };

    let daemon_warnings = daemon_info["warnings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for w in &daemon_warnings {
        if let Some(text) = w.as_str() {
            add_rec(format!("Address daemon warning: {}", clean_line(text, 200)));
        }
    }

    let apps_problem_count = unhealthy_apps
        .iter()
        .filter(|a| {
            matches!(
                a["state"].as_str().unwrap_or(""),
                "errored" | "unhealthy" | "backoff"
            )
        })
        .count();

    let healthy = audit_status == "ok"
        && audit_lost == 0
        && !audit_chain_broken
        && !audit_verify_failed
        && apps_problem_count == 0
        && adapters_failed == 0
        && orphan_count == 0;

    let summary = if healthy && adapters_warned == 0 && daemon_warnings.is_empty() {
        format!(
            "Healthy: {} app(s), {} adapter(s), audit ok, no orphan survivors.",
            app_rows.len(),
            audits.len()
        )
    } else if healthy {
        format!(
            "Healthy with warnings: {} app(s), {} adapter(s) ({} with warnings), audit ok.",
            app_rows.len(),
            audits.len(),
            adapters_warned
        )
    } else {
        let mut audit_notes = String::new();
        if audit_lost > 0 {
            audit_notes.push_str(&format!(", {audit_lost} audit event(s) lost"));
        }
        if audit_chain_broken {
            audit_notes.push_str(", audit chain broken");
        }
        if audit_verify_failed {
            audit_notes.push_str(", audit verification failed");
        }
        format!(
            "Attention needed: {} unhealthy/errored/backoff app(s), {} failed adapter audit(s), {} orphan survivor job(s), audit={audit_status}{audit_notes}.",
            apps_problem_count,
            adapters_failed,
            orphan_count,
        )
    };

    Ok(json!({
        "healthy": healthy,
        "summary": summary,
        "daemon": {
            "version": daemon_info["daemon_version"].clone(),
            "pid": daemon_info["pid"].clone(),
            "started_at": daemon_info["started_at"].clone(),
            "phase": daemon_info["phase"].clone(),
            "agent_socket": daemon_info["agent_socket"].clone(),
            "warnings": daemon_warnings,
        },
        "sandbox": daemon_info["sandbox"].clone(),
        "audit": {
            "status": audit_status,
            "lost": audit_lost,
            "verification": audit_verification,
        },
        "apps": {
            "total": app_rows.len(),
            "by_state": by_state,
            "attention": unhealthy_apps,
        },
        "orphan_survivors": {
            "count": orphan_count,
            "jobs": jobs,
        },
        "adapters": {
            "total": audits.len(),
            "failed": adapters_failed,
            "warned": adapters_warned,
            "audits": audits,
        },
        "recommendations": recommendations,
    }))
}

// ---- Tool dispatch ----------------------------------------------------------------------------

pub async fn dispatch_tool(
    daemon: &dyn Daemon,
    tool_name: &str,
    arguments: &Map<String, Value>,
) -> ToolOutcome {
    match tool_name {
        "oxidepm_daemon_status" => tool_daemon_status(daemon, arguments).await,
        "oxidepm_doctor" => tool_doctor(daemon, arguments).await,
        "oxidepm_status" => tool_status(daemon, arguments).await,
        "oxidepm_show" => tool_show(daemon, arguments).await,
        "oxidepm_describe" => tool_describe(daemon, arguments).await,
        "oxidepm_logs" => tool_logs(daemon, arguments).await,
        "oxidepm_reap_list" => tool_reap_list(daemon, arguments).await,
        "oxidepm_adapter_list" => tool_adapter_list(daemon, arguments).await,
        "oxidepm_adapter_info" => tool_adapter_info(daemon, arguments).await,
        "oxidepm_adapter_check" => tool_adapter_check(daemon, arguments).await,
        "oxidepm_adapter_propose" => tool_adapter_propose(daemon, arguments).await,
        "oxidepm_approval_request" => tool_approval_request(daemon, arguments).await,
        "oxidepm_approval_list" => tool_approval_list(daemon, arguments).await,
        "oxidepm_approval_show" => tool_approval_show(daemon, arguments).await,
        "oxidepm_approval_cancel" => tool_approval_cancel(daemon, arguments).await,
        "oxidepm_audit_tail" => tool_audit_tail(daemon, arguments).await,
        "oxidepm_audit_verify" => tool_audit_verify(daemon, arguments).await,
        other => ToolOutcome::InvalidParams(format!("unknown tool '{other}'")),
    }
}

fn from_fetch(result: Result<Value, FetchError>) -> ToolOutcome {
    match result {
        Ok(val) => ToolOutcome::ok(val),
        Err(err) => ToolOutcome::tool_error(err.code, err.message),
    }
}

async fn tool_daemon_status(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &[]) {
        return ToolOutcome::InvalidParams(msg);
    }
    from_fetch(fetch_daemon_status(daemon).await)
}

async fn tool_doctor(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &[]) {
        return ToolOutcome::InvalidParams(msg);
    }
    from_fetch(fetch_doctor(daemon).await)
}

async fn tool_status(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["name", "tag", "state"]) {
        return ToolOutcome::InvalidParams(msg);
    }
    let name = match opt_str(args, "name") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let tag = match opt_str(args, "tag") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let state = match opt_str(args, "state") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    for (k, v) in [("name", name), ("tag", tag), ("state", state)] {
        if let Some(s) = v {
            if s.trim().is_empty() || has_forbidden_chars(s) {
                return ToolOutcome::InvalidParams(format!("invalid filter '{k}'"));
            }
        }
    }
    from_fetch(fetch_apps_merged(daemon, name, tag, state).await)
}

async fn tool_show(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["app"]) {
        return ToolOutcome::InvalidParams(msg);
    }
    let app = match req_str(args, "app") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let selector = match parse_single_app_selector(app) {
        Ok(s) => s,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    match daemon_rpc(daemon, json!({ "type": "show", "selector": selector })).await {
        Ok(resp) => ToolOutcome::ok(json!({
            "app": resp.get("app").cloned().unwrap_or(Value::Null),
            "redacted": true,
        })),
        Err(err) => ToolOutcome::tool_error(err.code, err.message),
    }
}

async fn tool_describe(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["app"]) {
        return ToolOutcome::InvalidParams(msg);
    }
    let app = match req_str(args, "app") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let selector = match parse_single_app_selector(app) {
        Ok(s) => s,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    match daemon_rpc(daemon, json!({ "type": "describe", "selector": selector })).await {
        Ok(resp) => ToolOutcome::ok(json!({
            "name": resp.get("name").cloned().unwrap_or(Value::Null),
            "command": resp.get("command").cloned().unwrap_or(Value::Null),
            "args": resp.get("args").cloned().unwrap_or_else(|| json!([])),
            "cwd": resp.get("cwd").cloned().unwrap_or(Value::Null),
            "runtime": resp.get("runtime").cloned().unwrap_or(Value::Null),
            "env": resp.get("env").cloned().unwrap_or_else(|| json!({})),
            "reload": resp.get("reload").cloned().unwrap_or(Value::Null),
            "redacted": true,
        })),
        Err(err) => ToolOutcome::tool_error(err.code, err.message),
    }
}

async fn tool_logs(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["app", "lines", "stream"]) {
        return ToolOutcome::InvalidParams(msg);
    }
    let app = match req_str(args, "app") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let selector = match parse_single_app_selector(app) {
        Ok(s) => s,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let lines = match opt_u64(args, "lines") {
        Ok(Some(n)) if (1..=2000).contains(&n) => n as usize,
        Ok(Some(_)) => {
            return ToolOutcome::InvalidParams("lines must be between 1 and 2000".into())
        }
        Ok(None) => 100,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let stream = match opt_str(args, "stream") {
        Ok(Some(s @ ("both" | "stdout" | "stderr"))) => s,
        Ok(Some(_)) => {
            return ToolOutcome::InvalidParams(
                "stream must be 'both', 'stdout', or 'stderr'".into(),
            )
        }
        Ok(None) => "both",
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let (stdout, stderr) = match stream {
        "stdout" => (true, false),
        "stderr" => (false, true),
        _ => (true, true),
    };
    let req = json!({
        "type": "logs",
        "selector": selector,
        "lines": lines,
        "follow": false,
        "stdout": stdout,
        "stderr": stderr,
    });
    match daemon_rpc(daemon, req).await {
        Ok(resp) => {
            let clean_lines: Vec<String> = resp
                .get("lines")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(sanitize_log_line)
                        .collect()
                })
                .unwrap_or_default();
            ToolOutcome::ok(json!({
                "app": app,
                "stream": stream,
                "requested_lines": lines,
                "line_count": clean_lines.len(),
                "untrusted_app_logs": true,
                "scrubbed_by_daemon": true,
                "lines": clean_lines,
            }))
        }
        Err(err) => ToolOutcome::tool_error(err.code, err.message),
    }
}

async fn tool_reap_list(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["app"]) {
        return ToolOutcome::InvalidParams(msg);
    }
    let selector = match opt_str(args, "app") {
        Ok(Some(app)) => match parse_single_app_selector(app) {
            Ok(sel) => sel,
            Err(msg) => return ToolOutcome::InvalidParams(msg),
        },
        Ok(None) => json!({ "by": "all" }),
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    match daemon_rpc(
        daemon,
        json!({ "type": "reap", "selector": selector, "list": true }),
    )
    .await
    {
        Ok(resp) => {
            let jobs = resp
                .get("jobs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            ToolOutcome::ok(json!({
                "method": resp.get("method").cloned().unwrap_or(Value::Null),
                "list": true,
                "count": jobs.len(),
                "jobs": jobs,
            }))
        }
        Err(err) => ToolOutcome::tool_error(err.code, err.message),
    }
}

async fn tool_adapter_list(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["enabled_only", "state"]) {
        return ToolOutcome::InvalidParams(msg);
    }
    let enabled_only = match opt_bool(args, "enabled_only") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let state = match opt_str(args, "state") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    if let Some(s) = state {
        if s.trim().is_empty() || has_forbidden_chars(s) {
            return ToolOutcome::InvalidParams("invalid state filter".into());
        }
    }
    from_fetch(fetch_adapters_list(daemon, enabled_only, state).await)
}

async fn tool_adapter_info(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["name"]) {
        return ToolOutcome::InvalidParams(msg);
    }
    let name = match req_str(args, "name") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    if !is_valid_adapter_name(name) {
        return ToolOutcome::InvalidParams(format!("invalid adapter name '{name}'"));
    }
    from_fetch(fetch_adapter_info_json(daemon, name).await)
}

async fn tool_adapter_check(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["name"]) {
        return ToolOutcome::InvalidParams(msg);
    }
    let target = match opt_str(args, "name") {
        Ok(Some(n)) => {
            if !is_valid_adapter_name(n) {
                return ToolOutcome::InvalidParams(format!("invalid adapter name '{n}'"));
            }
            Some(n)
        }
        Ok(None) => None,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };

    let ds = match daemon_rpc(daemon, json!({ "type": "daemon_status" })).await {
        Ok(v) => v,
        Err(err) => return ToolOutcome::tool_error(err.code, err.message),
    };

    let records = if let Some(name) = target {
        match daemon_rpc(
            daemon,
            json!({ "type": "adapter", "op": "info", "name": name }),
        )
        .await
        {
            Ok(resp) => match serde_json::from_value::<AdapterRecord>(resp["adapter"].clone()) {
                Ok(rec) => vec![rec],
                Err(e) => {
                    return ToolOutcome::tool_error(
                        "E_DECODE",
                        format!("failed to parse adapter record: {e}"),
                    )
                }
            },
            Err(err) => return ToolOutcome::tool_error(err.code, err.message),
        }
    } else {
        match fetch_adapter_records(daemon).await {
            Ok(list) => list,
            Err(err) => return ToolOutcome::tool_error(err.code, err.message),
        }
    };

    let apps = match fetch_app_runtime_refs(daemon).await {
        Ok(a) => a,
        Err(err) => return ToolOutcome::tool_error(err.code, err.message),
    };

    let audits: Vec<AdapterAudit> = records.iter().map(|r| audit_adapter(r, &apps)).collect();
    let ok_count = audits.iter().filter(|a| a.status == "ok").count();
    let warn_count = audits.iter().filter(|a| a.status == "warn").count();
    let fail_count = audits.iter().filter(|a| a.status == "fail").count();

    ToolOutcome::ok(json!({
        "sandbox": ds.get("sandbox").cloned().unwrap_or(Value::Null),
        "checked_count": audits.len(),
        "summary": {
            "ok": ok_count,
            "warn": warn_count,
            "fail": fail_count,
        },
        "adapters": audits,
    }))
}

fn is_https_source(src: &str) -> bool {
    src.strip_prefix("https://")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'))
}

fn is_local_path_source(src: &str) -> bool {
    !src.contains("://")
        && (src.starts_with('/')
            || src.starts_with("./")
            || src.starts_with("../")
            || src.contains('/')
            || src.ends_with(".tar.gz"))
}

async fn tool_adapter_propose(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(
        args,
        &["action", "name", "source", "purge", "purpose", "ttl_secs"],
    ) {
        return ToolOutcome::InvalidParams(msg);
    }

    let action = match req_str(args, "action") {
        Ok(a @ ("import" | "enable" | "disable" | "remove" | "rollback")) => a,
        Ok(_) => {
            return ToolOutcome::InvalidParams(
                "action must be one of: import, enable, disable, remove, rollback".into(),
            )
        }
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let name = match req_str(args, "name") {
        Ok(n) if is_valid_adapter_name(n) => n,
        Ok(_) => {
            return ToolOutcome::InvalidParams("name must match ^[a-z][a-z0-9-]{0,31}$".into())
        }
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let purpose = match req_str(args, "purpose") {
        Ok(p) => {
            if let Err(msg) = validate_single_line("purpose", p, 512) {
                return ToolOutcome::InvalidParams(msg);
            }
            p
        }
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let source = match opt_str(args, "source") {
        Ok(Some(s)) => {
            if action != "import" {
                return ToolOutcome::InvalidParams(
                    "source is only allowed when action is 'import'".into(),
                );
            }
            if !is_safe_source_token(s) {
                return ToolOutcome::InvalidParams(
                    "source must not start with '-' or contain control characters, whitespace, or shell metacharacters"
                        .into(),
                );
            }
            if s != "bundled" && s != name && !is_https_source(s) && !is_local_path_source(s) {
                return ToolOutcome::InvalidParams(
                    "source must be 'bundled', the adapter name, a local archive path, or an https:// URL"
                        .into(),
                );
            }
            Some(s)
        }
        Ok(None) => None,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let purge = match opt_bool(args, "purge") {
        Ok(Some(true)) => {
            if action != "remove" {
                return ToolOutcome::InvalidParams(
                    "purge is only allowed when action is 'remove'".into(),
                );
            }
            true
        }
        Ok(Some(false)) | Ok(None) => false,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let ttl_secs = match opt_u64(args, "ttl_secs") {
        Ok(Some(t)) if (60..=86400).contains(&t) => t,
        Ok(Some(_)) => {
            return ToolOutcome::InvalidParams("ttl_secs must be between 60 and 86400".into())
        }
        Ok(None) => 900,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };

    // Live daemon preflight queries
    let records = match fetch_adapter_records(daemon).await {
        Ok(r) => r,
        Err(err) => return ToolOutcome::tool_error(err.code, err.message),
    };
    let apps = match fetch_app_runtime_refs(daemon).await {
        Ok(a) => a,
        Err(err) => return ToolOutcome::tool_error(err.code, err.message),
    };

    let existing = records.iter().find(|r| r.name == name);
    let mut warnings: Vec<String> = Vec::new();
    let mut extra_context = Map::new();

    let cli_command = match action {
        "import" => {
            if let Some(rec) = existing {
                warnings.push(format!(
                    "adapter '{name}' is already installed (version {}); importing will perform an update",
                    rec.version
                ));
            }
            match source {
                None | Some("bundled") => format!("oxidepm adapter import --bundled {name}"),
                Some(src) if src == name => format!("oxidepm adapter import {name}"),
                Some(src) => format!("oxidepm adapter import --sha256 <expected-sha256> -- {src}"),
            }
        }
        "enable" => {
            let Some(rec) = existing else {
                return ToolOutcome::tool_error(
                    "E_ADAPTER_NOT_FOUND",
                    format!("adapter '{name}' is not installed; propose 'import' first"),
                );
            };
            if rec.enabled {
                return ToolOutcome::tool_error(
                    "E_ALREADY_ENABLED",
                    format!("adapter '{name}' is already enabled"),
                );
            }
            if let Some(reason) = rec.yanked.as_deref().filter(|r| !r.is_empty()) {
                warnings.push(format!(
                    "installed version {} of '{name}' is yanked: {}",
                    rec.version,
                    clean_line(reason, 200)
                ));
            }
            let manifest = parse_manifest(&rec.manifest_json);
            let is_pure = manifest
                .as_ref()
                .is_some_and(|m| m.permissions.is_pure_class());
            extra_context.insert("fingerprint".into(), json!(rec.fingerprint));
            extra_context.insert("manifest".into(), summarize_manifest(&rec.manifest_json));
            extra_context.insert("yanked".into(), json!(rec.yanked));
            if is_pure {
                format!("oxidepm adapter enable {name} --yes")
            } else {
                format!("oxidepm adapter enable {name} --accept {}", rec.fingerprint)
            }
        }
        "disable" | "remove" => {
            let Some(rec) = existing else {
                return ToolOutcome::tool_error(
                    "E_ADAPTER_NOT_FOUND",
                    format!("adapter '{name}' is not installed"),
                );
            };
            if action == "disable" && !rec.enabled {
                warnings.push(format!("adapter '{name}' is already disabled"));
            }
            if name == "mcp" {
                warnings.push(format!(
                    "{action} on 'mcp' affects this MCP server adapter and can terminate or block future MCP sessions"
                ));
            }
            if is_security_adapter(name) {
                warnings.push(format!(
                    "'{name}' is a security/guardrail adapter; {action} reduces runtime monitoring and protections"
                ));
            }
            if let Some(manifest) = parse_manifest(&rec.manifest_json) {
                let deps = dependent_apps_for_manifest(&manifest, &apps);
                if !deps.is_empty() {
                    warnings.push(format!(
                        "registered app(s) rely on runtimes provided by '{name}': {}",
                        deps.join(", ")
                    ));
                    extra_context.insert("dependent_apps".into(), json!(deps));
                }
            }
            if action == "remove" && purge {
                warnings.push(format!(
                    "purge=true will permanently delete the state directory of '{name}'"
                ));
            }
            if action == "disable" {
                format!("oxidepm adapter disable {name}")
            } else if purge {
                format!("oxidepm adapter remove {name} --purge")
            } else {
                format!("oxidepm adapter remove {name}")
            }
        }
        "rollback" => {
            let Some(rec) = existing else {
                return ToolOutcome::tool_error(
                    "E_ADAPTER_NOT_FOUND",
                    format!("adapter '{name}' is not installed"),
                );
            };
            let Some(prev) = rec.prev_version.as_deref().filter(|p| !p.is_empty()) else {
                return ToolOutcome::tool_error(
                    "E_NO_PREVIOUS_VERSION",
                    format!("adapter '{name}' has no previous version available for rollback"),
                );
            };
            if name == "mcp" {
                warnings.push(
                    "rolling back 'mcp' replaces the currently active MCP server binary".into(),
                );
            }
            if is_security_adapter(name) {
                warnings.push(format!(
                    "rolling back security adapter '{name}' to version {prev}"
                ));
            }
            extra_context.insert("prev_version".into(), json!(prev));
            format!("oxidepm adapter rollback {name}")
        }
        _ => unreachable!(),
    };

    // Build deterministic canonical proposal JSON & SHA-256 digest
    let mut canonical_map = BTreeMap::new();
    canonical_map.insert("action", json!(action));
    canonical_map.insert("cli_command", json!(cli_command));
    canonical_map.insert("name", json!(name));
    canonical_map.insert("purge", json!(purge));
    canonical_map.insert("source", json!(source));
    let canonical_bytes = serde_json::to_vec(&canonical_map).unwrap_or_else(|_| Vec::new());
    let subject_sha256 = digest_hex(&canonical_bytes);

    let raw_subject = match (action, source, purge) {
        ("import", Some(src), _) => format!("adapter import {name} from {src}"),
        ("remove", _, true) => format!("adapter remove {name} (purge)"),
        _ => format!("adapter {action} {name}"),
    };
    let subject = clean_line(&raw_subject, 256);
    let kind = format!("adapter.{action}");

    // File the approval request (NEVER set handler or payload)
    let approval_resp = match daemon_rpc(
        daemon,
        json!({
            "type": "approval.request",
            "kind": kind,
            "subject": subject,
            "subject_sha256": subject_sha256,
            "purpose": purpose,
            "ttl_secs": ttl_secs,
        }),
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => return ToolOutcome::tool_error(err.code, err.message),
    };

    let approval = approval_resp
        .get("approval")
        .cloned()
        .unwrap_or(Value::Null);
    let approval_id = approval["id"].as_str().unwrap_or("<approval-id>");

    // Best-effort audit note (never fail the response after approval was already stored)
    let note_text = format!("mcp proposed {kind} for {name} (approval {approval_id})");
    if let Err(err) = daemon.audit_note(&note_text).await {
        eprintln!("mcp: audit_note failed: {err}");
    }

    let mut payload = json!({
        "approval": approval,
        "proposal_sha256": subject_sha256,
        "preflight_warnings": warnings,
        "human_steps": [
            format!("oxidepm approvals show {approval_id}"),
            format!("oxidepm approvals approve {approval_id}"),
            cli_command,
        ],
        "note": "Adapter mutations are human-only in OxidePM. A human must review and run the command at a terminal.",
    });
    if !extra_context.is_empty() {
        payload["preflight_context"] = Value::Object(extra_context);
    }

    ToolOutcome::ok(payload)
}

async fn tool_approval_request(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(
        args,
        &["kind", "subject", "purpose", "subject_sha256", "ttl_secs"],
    ) {
        return ToolOutcome::InvalidParams(msg);
    }

    let kind = match req_str(args, "kind") {
        Ok(k) => {
            if let Err(msg) = validate_approval_kind(k) {
                return ToolOutcome::InvalidParams(msg);
            }
            k
        }
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let subject = match req_str(args, "subject") {
        Ok(s) => {
            if let Err(msg) = validate_single_line("subject", s, 256) {
                return ToolOutcome::InvalidParams(msg);
            }
            if s.trim() == "*" {
                return ToolOutcome::InvalidParams(
                    "subject must name a specific action, not '*'".into(),
                );
            }
            s
        }
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let purpose = match req_str(args, "purpose") {
        Ok(p) => {
            if let Err(msg) = validate_single_line("purpose", p, 512) {
                return ToolOutcome::InvalidParams(msg);
            }
            p
        }
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let subject_sha256 = match opt_str(args, "subject_sha256") {
        Ok(Some(hex)) => {
            if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return ToolOutcome::InvalidParams(
                    "subject_sha256 must be 64 hexadecimal characters".into(),
                );
            }
            Some(hex.to_ascii_lowercase())
        }
        Ok(None) => None,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let ttl_secs = match opt_u64(args, "ttl_secs") {
        Ok(Some(t)) if (1..=86400).contains(&t) => Some(t),
        Ok(Some(_)) => {
            return ToolOutcome::InvalidParams("ttl_secs must be between 1 and 86400".into())
        }
        Ok(None) => None,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };

    let req = json!({
        "type": "approval.request",
        "kind": kind,
        "subject": subject,
        "subject_sha256": subject_sha256,
        "purpose": purpose,
        "ttl_secs": ttl_secs,
    });

    match daemon_rpc(daemon, req).await {
        Ok(resp) => {
            let approval = resp.get("approval").cloned().unwrap_or(Value::Null);
            let id = approval["id"].as_str().unwrap_or("<approval-id>");
            ToolOutcome::ok(json!({
                "approval": approval,
                "human_steps": [
                    format!("oxidepm approvals show {id}"),
                    format!("oxidepm approvals approve {id}"),
                ],
            }))
        }
        Err(err) => ToolOutcome::tool_error(err.code, err.message),
    }
}

async fn tool_approval_list(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["state", "offset", "handled_by_me"]) {
        return ToolOutcome::InvalidParams(msg);
    }

    let state =
        match opt_str(args, "state") {
            Ok(Some(s)) => match ApprovalState::from_wire(s) {
                Some(_) => Some(s),
                None => return ToolOutcome::InvalidParams(
                    "state must be one of: pending, approved, denied, expired, cancelled, consumed"
                        .into(),
                ),
            },
            Ok(None) => None,
            Err(msg) => return ToolOutcome::InvalidParams(msg),
        };
    let offset = match opt_u64(args, "offset") {
        Ok(Some(v)) => match u32::try_from(v) {
            Ok(n) => n,
            Err(_) => return ToolOutcome::InvalidParams("offset exceeds u32 range".into()),
        },
        Ok(None) => 0,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let handled_by_me = match opt_bool(args, "handled_by_me") {
        Ok(v) => v.unwrap_or(false),
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };

    let mut req = json!({
        "type": "approval.list",
        "state": state,
        "offset": offset,
    });
    if handled_by_me {
        req["handled_by_me"] = json!(true);
    }

    match daemon_rpc(daemon, req).await {
        Ok(resp) => ToolOutcome::ok(json!({
            "approvals": resp.get("approvals").cloned().unwrap_or_else(|| json!([])),
            "next_offset": resp.get("next_offset").cloned().unwrap_or(Value::Null),
            "note": "Adapters only see approvals requested by adapter:mcp or addressed to handler mcp.",
        })),
        Err(err) => ToolOutcome::tool_error(err.code, err.message),
    }
}

async fn tool_approval_show(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["id"]) {
        return ToolOutcome::InvalidParams(msg);
    }
    let id = match req_str(args, "id") {
        Ok(id) if valid_id(id) => id,
        Ok(_) => {
            return ToolOutcome::InvalidParams(
                "id must be an approval identifier matching apr_<32 lowercase hex>".into(),
            )
        }
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    match daemon_rpc(daemon, json!({ "type": "approval.show", "id": id })).await {
        Ok(resp) => ToolOutcome::ok(json!({
            "approval": resp.get("approval").cloned().unwrap_or(Value::Null),
        })),
        Err(err) => ToolOutcome::tool_error(err.code, err.message),
    }
}

async fn tool_approval_cancel(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["id"]) {
        return ToolOutcome::InvalidParams(msg);
    }
    let id = match req_str(args, "id") {
        Ok(id) if valid_id(id) => id,
        Ok(_) => {
            return ToolOutcome::InvalidParams(
                "id must be an approval identifier matching apr_<32 lowercase hex>".into(),
            )
        }
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    match daemon_rpc(daemon, json!({ "type": "approval.cancel", "id": id })).await {
        Ok(resp) => ToolOutcome::ok(json!({
            "approval": resp.get("approval").cloned().unwrap_or(Value::Null),
        })),
        Err(err) => ToolOutcome::tool_error(err.code, err.message),
    }
}

async fn map_audit_read_error(daemon: &dyn Daemon, err: FetchError) -> ToolOutcome {
    let maybe_unsupported = err.code == "E_UNSUPPORTED"
        || err.code == "E_DAEMON_ERROR"
        || err.message.contains("unknown variant");
    if maybe_unsupported {
        if let Ok(hello) =
            daemon_rpc(daemon, json!({ "type": "hello", "client": "oxidepm-mcp" })).await
        {
            let supported = hello["features"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|f| f.as_str() == Some("audit-read")));
            if !supported {
                return ToolOutcome::tool_error(
                    "E_UNSUPPORTED",
                    "connected oxidepmd does not advertise the 'audit-read' feature; run 'oxidepm audit' locally or upgrade oxidepmd",
                );
            }
        }
    }
    ToolOutcome::tool_error(err.code, err.message)
}

fn validate_audit_filter<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, String> {
    match opt_str(args, key)? {
        None => Ok(None),
        Some(s) => {
            let count = s.chars().count();
            if !(1..=64).contains(&count) || has_forbidden_chars(s) {
                return Err(format!(
                    "parameter '{key}' must be 1..=64 characters without control characters"
                ));
            }
            Ok(Some(s))
        }
    }
}

async fn tool_audit_tail(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["limit", "app", "actor", "op", "since", "security"])
    {
        return ToolOutcome::InvalidParams(msg);
    }

    let limit = match opt_u64(args, "limit") {
        Ok(Some(n)) if (1..=500).contains(&n) => Some(n as u32),
        Ok(Some(_)) => return ToolOutcome::InvalidParams("limit must be between 1 and 500".into()),
        Ok(None) => None,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let app = match validate_audit_filter(args, "app") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let actor = match validate_audit_filter(args, "actor") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let op = match validate_audit_filter(args, "op") {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let since = match opt_str(args, "since") {
        Ok(Some(raw)) => {
            if has_forbidden_chars(raw) || oxidepm_time::Timestamp::parse_rfc3339(raw).is_err() {
                return ToolOutcome::InvalidParams(
                    "parameter 'since' must be a valid RFC 3339 timestamp".into(),
                );
            }
            Some(raw)
        }
        Ok(None) => None,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let security = match opt_bool(args, "security") {
        Ok(v) => v.unwrap_or(false),
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };

    let mut req = Map::new();
    req.insert("type".into(), json!("audit.tail"));
    if let Some(n) = limit {
        req.insert("limit".into(), json!(n));
    }
    if let Some(v) = app {
        req.insert("app".into(), json!(v));
    }
    if let Some(v) = actor {
        req.insert("actor".into(), json!(v));
    }
    if let Some(v) = op {
        req.insert("op".into(), json!(v));
    }
    if let Some(v) = since {
        req.insert("since".into(), json!(v));
    }
    if security {
        req.insert("security".into(), json!(true));
    }

    match daemon_rpc(daemon, Value::Object(req)).await {
        Ok(resp) => {
            let lines = resp
                .get("lines")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let count = lines.len();
            ToolOutcome::ok(json!({
                "file": resp.get("file").cloned().unwrap_or(Value::Null),
                "security": security,
                "count": count,
                "matched": resp.get("matched").cloned().unwrap_or_else(|| json!(count)),
                "truncated": resp.get("truncated").cloned().unwrap_or(Value::Bool(false)),
                "lines": lines,
            }))
        }
        Err(err) => map_audit_read_error(daemon, err).await,
    }
}

async fn tool_audit_verify(daemon: &dyn Daemon, args: &Map<String, Value>) -> ToolOutcome {
    if let Err(msg) = ensure_known_keys(args, &["security", "expect_head"]) {
        return ToolOutcome::InvalidParams(msg);
    }

    let security = match opt_bool(args, "security") {
        Ok(v) => v.unwrap_or(false),
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };
    let expect_head = match opt_str(args, "expect_head") {
        Ok(Some(head)) => {
            if !(12..=32).contains(&head.len()) || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
                return ToolOutcome::InvalidParams(
                    "parameter 'expect_head' must be 12 to 32 hexadecimal digits".into(),
                );
            }
            Some(head.to_ascii_lowercase())
        }
        Ok(None) => None,
        Err(msg) => return ToolOutcome::InvalidParams(msg),
    };

    let mut req = Map::new();
    req.insert("type".into(), json!("audit.verify"));
    if security {
        req.insert("security".into(), json!(true));
    }
    if let Some(head) = expect_head {
        req.insert("expect_head".into(), json!(head));
    }

    match daemon_rpc(daemon, Value::Object(req)).await {
        Ok(resp) => ToolOutcome::ok(json!({
            "file": resp.get("file").cloned().unwrap_or(Value::Null),
            "security": security,
            "ok": resp.get("ok").cloned().unwrap_or(Value::Bool(false)),
            "files_checked": resp.get("files_checked").cloned().unwrap_or_else(|| json!(0)),
            "lines": resp.get("lines").cloned().unwrap_or_else(|| json!(0)),
            "first_ts": resp.get("first_ts").cloned().unwrap_or(Value::Null),
            "last_ts": resp.get("last_ts").cloned().unwrap_or(Value::Null),
            "head": resp.get("head").cloned().unwrap_or(Value::Null),
            "break": resp.get("break").cloned().unwrap_or(Value::Null),
            "window_starts_after_rotation": resp.get("window_starts_after_rotation").cloned().unwrap_or(Value::Bool(false)),
            "torn_writes": resp.get("torn_writes").cloned().unwrap_or_else(|| json!([])),
            "torn_writes_more": resp.get("torn_writes_more").cloned().unwrap_or_else(|| json!(0)),
            "checkpoint": resp.get("checkpoint").cloned().unwrap_or(Value::Null),
            "checkpoint_outside_window": resp.get("checkpoint_outside_window").cloned().unwrap_or(Value::Bool(false)),
        })),
        Err(err) => map_audit_read_error(daemon, err).await,
    }
}
