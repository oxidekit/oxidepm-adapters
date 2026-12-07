//! Daemon host RPC client abstraction with bounded per-request timeout.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use oxidepm_adapter_kit::audit;
use oxidepm_adapter_sdk::{Host, HostError, RequestOptions};
use serde_json::Value;

/// Maximum time any single daemon host RPC may wait before failing.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Transport or host-layer error when contacting `oxidepmd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonError {
    pub code: Option<String>,
    pub message: String,
}

impl DaemonError {
    pub fn new(code: Option<impl Into<String>>, message: impl Into<String>) -> Self {
        Self {
            code: code.map(Into::into),
            message: message.into(),
        }
    }
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            Some(code) => write!(f, "{code}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for DaemonError {}

/// Interface to the OxidePM daemon host API.
#[async_trait]
pub trait Daemon: Send + Sync {
    /// Send a daemon IPC request object and return the daemon response object.
    async fn call(&self, request: Value) -> Result<Value, DaemonError>;

    /// Record a short sanitized audit note attributed to `adapter:mcp`.
    async fn audit_note(&self, text: &str) -> Result<(), DaemonError>;
}

/// Live daemon client backed by `oxidepm_adapter_sdk::Host`.
pub struct HostDaemon {
    host: Host,
    end_user: Option<String>,
}

impl HostDaemon {
    pub fn new(host: Host, end_user: Option<String>) -> Self {
        Self { host, end_user }
    }
}

#[async_trait]
impl Daemon for HostDaemon {
    async fn call(&self, request: Value) -> Result<Value, DaemonError> {
        let options = RequestOptions {
            dry_run: false,
            end_user: self.end_user.clone(),
        };
        match tokio::time::timeout(REQUEST_TIMEOUT, self.host.request_with(request, options)).await
        {
            Err(_) => Err(DaemonError::new(
                Some("E_TIMEOUT"),
                "the daemon did not answer in time",
            )),
            Ok(Ok(response)) => Ok(response),
            Ok(Err(HostError::Gone)) => Err(DaemonError::new(
                Some("E_DAEMON_GONE"),
                "the daemon is gone",
            )),
            Ok(Err(HostError::Refused(err))) => Err(DaemonError::new(
                err.name().map(str::to_string),
                err.message,
            )),
        }
    }

    async fn audit_note(&self, text: &str) -> Result<(), DaemonError> {
        match tokio::time::timeout(REQUEST_TIMEOUT, audit::audit_note(&self.host, text)).await {
            Err(_) => Err(DaemonError::new(Some("E_TIMEOUT"), "audit note timed out")),
            Ok(Ok(())) => Ok(()),
            Ok(Err(HostError::Gone)) => Err(DaemonError::new(
                Some("E_DAEMON_GONE"),
                "the daemon is gone",
            )),
            Ok(Err(HostError::Refused(err))) => Err(DaemonError::new(
                err.name().map(str::to_string),
                err.message,
            )),
        }
    }
}

/// Inspect a daemon response object and surface `type == "error"` as `(code, message)`.
pub fn check_response(response: Value) -> Result<Value, (String, String)> {
    if response.get("type").and_then(Value::as_str) == Some("error") {
        let code = response
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("E_DAEMON_ERROR")
            .to_string();
        let message = response
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("daemon returned an error")
            .to_string();
        return Err((code, message));
    }
    Ok(response)
}
