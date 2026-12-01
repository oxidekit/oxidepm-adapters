//! Ledger runs under the daemon's adapter protocol.

mod verbs;

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use serde_json::json;

struct LedgerService {
    state: PathBuf,
    host: Host,
}

#[async_trait]
impl Service for LedgerService {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let reply = if call.verb == "ledger" {
            tokio::task::spawn_blocking(move || verbs::execute(&self.state, &self.host, &call))
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)))
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown verb"))
        };
        match reply {
            Ok(reply) => {
                match reply.output {
                    verbs::ReplyOutput::Stdout(chunks) => {
                        for chunk in chunks {
                            out.stdout(chunk);
                        }
                    }
                    verbs::ReplyOutput::Stderr(message) => out.stderr(message),
                }
                InvokeResult {
                    exit_code: reply.exit_code,
                    result: Some(reply.data),
                }
            }
            Err(error) => {
                let message = error.to_string();
                let message = &message[..message.floor_char_boundary(2048)];
                out.stderr(format!("{message}\n"));
                InvokeResult {
                    exit_code: if error.kind() == io::ErrorKind::InvalidInput {
                        2
                    } else {
                        1
                    },
                    result: Some(json!({"error": message})),
                }
            }
        }
    }

    async fn shutdown(self: Arc<Self>) {}
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host("ledger", env!("CARGO_PKG_VERSION"), |init, host| {
        LedgerService {
            state: PathBuf::from(&init.paths.state),
            host,
        }
    })
    .await;
    if let Exit::Refused(reason) = exit {
        eprintln!("ledger: {reason}");
        std::process::exit(1);
    }
}
