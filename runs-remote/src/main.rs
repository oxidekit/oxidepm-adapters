use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs_remote::{invoke, Tools, NAME};
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use serde_json::json;
use tokio::time::{interval_at, Instant};

struct RunsRemote {
    host: Host,
    state: PathBuf,
    tools: Tools,
}

#[async_trait]
impl Service for RunsRemote {
    async fn event(self: Arc<Self>, _: EventParams) {}
    async fn shutdown(self: Arc<Self>) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let relay = out.clone();
        let mut work = tokio::task::spawn_blocking(move || {
            invoke(
                &self.tools,
                &self.host,
                &self.state,
                call,
                &mut |stream, text| match stream {
                    OutputStream::Stdout => relay.stdout(text),
                    OutputStream::Stderr | OutputStream::Status => relay.stderr(text),
                },
            )
        });
        // SSH output is collected at the end of each command. Keep long commands from
        // being treated as idle by the daemon while the adapter is still awaiting SSH.
        let period = Duration::from_secs(30);
        let mut progress = interval_at(Instant::now() + period, period);
        loop {
            tokio::select! {
                reply = &mut work => return reply.unwrap_or_else(|error| {
                    let error = format!("Remote invocation failed: {error}");
                    out.stderr(&error);
                    InvokeResult { exit_code: 1, result: Some(json!({"error": error})) }
                }),
                _ = progress.tick() => out.stderr("Waiting for the remote operation"),
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host(NAME, env!("CARGO_PKG_VERSION"), |init, host| RunsRemote {
        host,
        state: PathBuf::from(&init.paths.state),
        tools: Tools::default(),
    })
    .await;
    if let Exit::Refused(reason) = exit {
        eprintln!("{NAME}: {reason}");
        std::process::exit(1);
    }
}
