//! Artifacts runs under the daemon's adapter protocol.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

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
        let command = call.argv.first().map(String::as_str);
        let manifest_call = command != Some("protect");
        let hashes_files = matches!(command, Some("add" | "verify"));
        let reply = if call.verb == "artifacts" {
            let mut task = tokio::task::spawn_blocking(move || {
                let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
                if !manifest_call {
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
            });
            let period = Duration::from_secs(30);
            let mut heartbeat =
                tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            loop {
                tokio::select! {
                    result = &mut task => break result.unwrap_or_else(|error| Err(io::Error::other(error))),
                    _ = heartbeat.tick(), if hashes_files => {
                        out.stderr("Still checking artifact files.\n");
                    }
                }
            }
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown verb"))
        };
        match reply {
            Ok(reply) => {
                if manifest_call {
                    write_manifest_text(&out, &reply.text);
                } else {
                    out.stdout(reply.text);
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

fn write_manifest_text(out: &Output, text: &str) {
    // Keep whole lines in each frame and leave space for JSON escaping.
    const FRAME_TEXT: usize = 32 * 1024;
    let mut frame = String::new();
    for line in text.split_inclusive('\n') {
        if frame.len() + line.len() > FRAME_TEXT && !frame.is_empty() {
            out.stdout(std::mem::take(&mut frame));
        }
        frame.push_str(line);
    }
    if !frame.is_empty() {
        out.stdout(frame);
    }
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
