//! Runs under the daemon's adapter protocol.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_runs::{verbs, STOPPING};
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use serde_json::json;

struct RunsService {
    state: PathBuf,
    host: Host,
}

#[async_trait]
impl Service for RunsService {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let reply = tokio::task::spawn_blocking(move || {
            verbs::execute_with_host(&self.state, &call, &self.host)
        })
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)));
        match reply {
            Ok(reply) => {
                out.stdout(reply.text);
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

    async fn shutdown(self: Arc<Self>) {
        STOPPING.store(true, Ordering::Relaxed);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host("runs", env!("CARGO_PKG_VERSION"), |init, host| {
        RunsService {
            state: PathBuf::from(&init.paths.state),
            host,
        }
    })
    .await;
    if let Exit::Refused(reason) = exit {
        eprintln!("runs: {reason}");
        std::process::exit(1);
    }
}
