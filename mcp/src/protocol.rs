//! MCP JSON-RPC 2.0 framing, version negotiation, and bounded stdio line reading.

use std::io;

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Hard cap on any single incoming JSON-RPC line over stdio (256 KiB).
pub const MAX_LINE_BYTES: usize = 256 * 1024;

/// Supported MCP protocol versions, ordered newest first.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Fallback MCP protocol version when the client requests an unrecognized version.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

pub const SERVER_NAME: &str = "oxidepm-mcp";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const SERVER_INSTRUCTIONS: &str = "Read-only OxidePM MCP server. Inspect apps, logs, daemon/sandbox health, adapters, and adapter-owned approvals. Mutating process or adapter actions require human confirmation via the OxidePM CLI and Approval Inbox.";

pub const ERR_PARSE: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_INTERNAL: i64 = -32603;
pub const ERR_RESOURCE_NOT_FOUND: i64 = -32002;

/// Outcome of reading one newline-delimited frame under a strict byte ceiling.
#[derive(Debug, PartialEq, Eq)]
pub enum LineRead {
    Line(String),
    Oversized,
    InvalidUtf8,
    Eof,
}

/// Read one `\n`-terminated line up to `max_bytes` without allocating beyond the cap.
/// If a line exceeds `max_bytes`, the remainder up to the next `\n` (or EOF) is drained
/// and `LineRead::Oversized` is returned so subsequent valid lines continue to work.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<LineRead> {
    let mut buf: Vec<u8> = Vec::new();
    let mut oversized = false;
    let mut any_bytes = false;

    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if !any_bytes {
                return Ok(LineRead::Eof);
            }
            break;
        }
        any_bytes = true;

        let newline_pos = chunk.iter().position(|&b| b == b'\n');
        let take_len = newline_pos.map(|pos| pos + 1).unwrap_or(chunk.len());
        let payload_len = newline_pos.unwrap_or(chunk.len());

        if !oversized {
            if buf.len().saturating_add(payload_len) > max_bytes {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&chunk[..payload_len]);
            }
        }

        reader.consume(take_len);
        if newline_pos.is_some() {
            break;
        }
    }

    if oversized {
        return Ok(LineRead::Oversized);
    }

    if buf.last() == Some(&b'\r') {
        buf.pop();
    }

    match String::from_utf8(buf) {
        Ok(line) => Ok(LineRead::Line(line)),
        Err(_) => Ok(LineRead::InvalidUtf8),
    }
}

/// Negotiate the MCP protocol version with a connecting client.
pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    if let Some(req) = requested {
        if let Some(&matched) = SUPPORTED_PROTOCOL_VERSIONS.iter().find(|&&v| v == req) {
            return matched;
        }
    }
    DEFAULT_PROTOCOL_VERSION
}

/// Parsed incoming JSON-RPC 2.0 line.
#[derive(Debug, Clone, PartialEq)]
pub enum IncomingMessage {
    Blank,
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Error {
        id: Value,
        code: i64,
        message: String,
    },
}

fn is_valid_id(value: &Value) -> bool {
    match value {
        Value::String(_) => true,
        Value::Number(n) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

/// Parse one UTF-8 line as a JSON-RPC 2.0 request or notification.
pub fn parse_message(line: &str) -> IncomingMessage {
    if line.trim().is_empty() {
        return IncomingMessage::Blank;
    }

    let value: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            return IncomingMessage::Error {
                id: Value::Null,
                code: ERR_PARSE,
                message: format!("parse error: {err}"),
            };
        }
    };

    let Some(obj) = value.as_object() else {
        return IncomingMessage::Error {
            id: Value::Null,
            code: ERR_INVALID_REQUEST,
            message: "invalid request: expected a JSON-RPC 2.0 object".to_string(),
        };
    };

    let id = match obj.get("id") {
        None => None,
        Some(v) if is_valid_id(v) => Some(v.clone()),
        Some(_) => {
            return IncomingMessage::Error {
                id: Value::Null,
                code: ERR_INVALID_REQUEST,
                message: "invalid request: id must be a string or integer".to_string(),
            };
        }
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return IncomingMessage::Error {
            id: id.unwrap_or(Value::Null),
            code: ERR_INVALID_REQUEST,
            message: "invalid request: jsonrpc must be \"2.0\"".to_string(),
        };
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return IncomingMessage::Error {
            id: id.unwrap_or(Value::Null),
            code: ERR_INVALID_REQUEST,
            message: "invalid request: method must be a string".to_string(),
        };
    };
    if method.is_empty() {
        return IncomingMessage::Error {
            id: id.unwrap_or(Value::Null),
            code: ERR_INVALID_REQUEST,
            message: "invalid request: method must not be empty".to_string(),
        };
    }

    let params = match obj.get("params") {
        None | Some(Value::Null) => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => {
            return IncomingMessage::Error {
                id: id.unwrap_or(Value::Null),
                code: ERR_INVALID_PARAMS,
                message: "invalid params: expected an object".to_string(),
            };
        }
    };

    match id {
        Some(id) => IncomingMessage::Request {
            id,
            method: method.to_string(),
            params,
        },
        None => IncomingMessage::Notification {
            method: method.to_string(),
            params,
        },
    }
}

/// Build a JSON-RPC 2.0 success response object.
pub fn response_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

/// Build a JSON-RPC 2.0 error response object.
pub fn response_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

/// Build the `initialize` response payload.
pub fn initialize_result(protocol_version: &str) -> Value {
    json!({
        "protocolVersion": protocol_version,
        "capabilities": {
            "tools": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false },
        },
        "serverInfo": {
            "name": SERVER_NAME,
            "version": SERVER_VERSION,
        },
        "instructions": SERVER_INSTRUCTIONS,
    })
}
