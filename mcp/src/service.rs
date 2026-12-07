//! Adapter SDK service implementation for the `oxidepm mcp` session verb.

use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{Host, Output, Service};
use tokio::io::BufReader;
use tokio::sync::Notify;

use crate::daemon::HostDaemon;
use crate::server::run_stdio;

/// Adapter service serving the `oxidepm mcp` stdio session verb.
pub struct McpService {
    host: Host,
    session: bool,
    shutdown: Arc<Notify>,
}

impl McpService {
    pub fn new(host: Host, session: bool) -> Self {
        Self {
            host,
            session,
            shutdown: Arc::new(Notify::new()),
        }
    }
}

#[async_trait]
impl Service for McpService {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        if !self.session {
            out.stderr("mcp runs as a stdio session: start it with oxidepm mcp\n");
            return InvokeResult {
                exit_code: 2,
                result: None,
            };
        }
        if call.verb != "mcp" {
            eprintln!("mcp: unknown verb '{}'", call.verb);
            return InvokeResult {
                exit_code: 2,
                result: None,
            };
        }
        if !call.argv.is_empty() {
            eprintln!("mcp: oxidepm mcp takes no arguments");
            return InvokeResult {
                exit_code: 2,
                result: None,
            };
        }

        let end_user = format!("{}:{}", call.actor.class, call.actor.label);
        let daemon = Arc::new(HostDaemon::new(self.host.clone(), Some(end_user)));
        let stdin = BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();

        let exit_code = match run_stdio(daemon, stdin, stdout, Arc::clone(&self.shutdown)).await {
            Ok(()) => 0,
            Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => 0,
            Err(err) => {
                eprintln!("mcp: stdio transport error: {err}");
                1
            }
        };

        InvokeResult {
            exit_code,
            result: None,
        }
    }

    async fn shutdown(self: Arc<Self>) {
        self.shutdown.notify_waiters();
    }
}
