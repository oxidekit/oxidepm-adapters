//! Artifacts runs under the daemon's adapter protocol.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_artifacts::{manifest, protect};
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use serde_json::json;

struct ArtifactsService {
    state: PathBuf,
    host: Host,
}

#[async_trait]
impl Service for ArtifactsService {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let reply = if call.verb == "artifacts" {
            tokio::task::spawn_blocking(move || {
                let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
                if args.first() == Some(&"protect") {
                    protect::execute(&self.state, &self.host, &call)
                } else {
                    manifest::execute(
                        &self.state,
                        Path::new(&call.cwd),
                        &call.actor,
                        call.dry_run,
                        &args,
                    )
                }
            })
            .await
            .unwrap_or_else(|error| Err(io::Error::other(error)))
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown verb"))
        };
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

    async fn shutdown(self: Arc<Self>) {}
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host("artifacts", env!("CARGO_PKG_VERSION"), |init, host| {
        ArtifactsService {
            state: PathBuf::from(&init.paths.state),
            host,
        }
    })
    .await;
    if let Exit::Refused(reason) = exit {
        eprintln!("artifacts: {reason}");
        std::process::exit(1);
    }
}
