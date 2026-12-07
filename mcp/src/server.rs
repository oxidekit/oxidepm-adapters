//! Stateful MCP JSON-RPC 2.0 server and stdio transport loop.

use std::io;
use std::sync::Arc;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;

use crate::daemon::Daemon;
use crate::protocol::{
    initialize_result, negotiate_protocol_version, parse_message, read_bounded_line,
    response_error, response_ok, IncomingMessage, LineRead, ERR_INVALID_PARAMS,
    ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, ERR_PARSE, MAX_LINE_BYTES,
};
use crate::resources::{read_resource, resource_templates, static_resources};
use crate::tools::{dispatch_tool, tool_definitions};

/// Stateful JSON-RPC 2.0 MCP server for a single stdio session.
pub struct McpServer {
    daemon: Arc<dyn Daemon>,
    initialized: bool,
}

impl McpServer {
    pub fn new(daemon: Arc<dyn Daemon>) -> Self {
        Self {
            daemon,
            initialized: false,
        }
    }

    /// Process one incoming JSON-RPC line and optionally return a JSON-RPC response object.
    pub async fn handle_line(&mut self, line: &str) -> Option<Value> {
        match parse_message(line) {
            IncomingMessage::Blank => None,
            IncomingMessage::Error { id, code, message } => Some(response_error(id, code, message)),
            IncomingMessage::Notification { method, .. } => {
                // Notifications never receive a JSON-RPC response.
                let _ = method;
                None
            }
            IncomingMessage::Request { id, method, params } => {
                Some(self.handle_request(id, &method, params).await)
            }
        }
    }

    async fn handle_request(&mut self, id: Value, method: &str, params: Value) -> Value {
        if method == "ping" {
            return response_ok(id, json!({}));
        }

        if method == "initialize" {
            let requested = params.get("protocolVersion").and_then(Value::as_str);
            let negotiated = negotiate_protocol_version(requested);
            self.initialized = true;
            return response_ok(id, initialize_result(negotiated));
        }

        if !self.initialized {
            return response_error(id, ERR_INVALID_REQUEST, "server not initialized");
        }

        match method {
            "tools/list" => response_ok(id, json!({ "tools": tool_definitions() })),
            "tools/call" => self.handle_tools_call(id, params).await,
            "resources/list" => response_ok(id, json!({ "resources": static_resources() })),
            "resources/templates/list" => {
                response_ok(id, json!({ "resourceTemplates": resource_templates() }))
            }
            "resources/read" => self.handle_resources_read(id, params).await,
            _ => response_error(
                id,
                ERR_METHOD_NOT_FOUND,
                format!("method not found: {method}"),
            ),
        }
    }

    async fn handle_tools_call(&self, id: Value, params: Value) -> Value {
        let Some(obj) = params.as_object() else {
            return response_error(id, ERR_INVALID_PARAMS, "params must be an object");
        };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            return response_error(id, ERR_INVALID_PARAMS, "missing string parameter 'name'");
        };
        let empty = Map::new();
        let arguments = match obj.get("arguments") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(map)) => map,
            Some(_) => {
                return response_error(id, ERR_INVALID_PARAMS, "'arguments' must be an object")
            }
        };

        let outcome = dispatch_tool(self.daemon.as_ref(), name, arguments).await;
        match outcome.into_mcp_result() {
            Ok(result) => response_ok(id, result),
            Err(msg) => response_error(id, ERR_INVALID_PARAMS, msg),
        }
    }

    async fn handle_resources_read(&self, id: Value, params: Value) -> Value {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return response_error(id, ERR_INVALID_PARAMS, "missing string parameter 'uri'");
        };
        match read_resource(self.daemon.as_ref(), uri).await {
            Ok(result) => response_ok(id, result),
            Err((code, msg)) => response_error(id, code, msg),
        }
    }
}

/// Write one compact JSON-RPC 2.0 response line followed by `\n` and flush immediately.
async fn write_response<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> io::Result<()> {
    let mut line =
        serde_json::to_string(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

/// Drive the MCP JSON-RPC loop over arbitrary async buffered reader and writer until EOF
/// or `shutdown` is notified.
pub async fn run_stdio<R, W>(
    daemon: Arc<dyn Daemon>,
    mut reader: R,
    mut writer: W,
    shutdown: Arc<Notify>,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut server = McpServer::new(daemon);
    loop {
        let read = tokio::select! {
            biased;
            _ = shutdown.notified() => break,
            res = read_bounded_line(&mut reader, MAX_LINE_BYTES) => res?,
        };

        let reply = match read {
            LineRead::Eof => break,
            LineRead::Oversized => Some(response_error(
                Value::Null,
                ERR_INVALID_REQUEST,
                "request exceeds 256 KiB limit",
            )),
            LineRead::InvalidUtf8 => Some(response_error(
                Value::Null,
                ERR_PARSE,
                "parse error: invalid UTF-8",
            )),
            LineRead::Line(line) => server.handle_line(&line).await,
        };

        if let Some(resp) = reply {
            write_response(&mut writer, &resp).await?;
        }
    }
    Ok(())
}
