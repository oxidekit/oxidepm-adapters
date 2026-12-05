use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs::STOPPING;
use oxidepm_adapter_runs_upgrade::{invoke, NAME};
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use serde_json::json;
use tokio::signal::unix::{signal, SignalKind};
use tokio::time::{interval_at, Instant};

struct Upgrade {
    host: Host,
    state: PathBuf,
}

#[async_trait]
impl Service for Upgrade {
    async fn event(self: Arc<Self>, _: EventParams) {}
    async fn shutdown(self: Arc<Self>) {
        STOPPING.store(true, Ordering::Relaxed);
    }

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let relay = out.clone();
        let mut work = tokio::task::spawn_blocking(move || {
            invoke(
                &self.host,
                &self.state,
                call,
                &mut |stream, text| match stream {
                    OutputStream::Stdout => relay.stdout(text),
                    OutputStream::Stderr | OutputStream::Status => relay.stderr(text),
                },
            )
        });
        let period = Duration::from_secs(30);
        let mut heartbeat = interval_at(Instant::now() + period, period);
        loop {
            tokio::select! {
                reply = &mut work => return reply.unwrap_or_else(|error| {
                    let error = format!("Rolling upgrade invocation failed: {error}");
                    out.stderr(&error);
                    InvokeResult { exit_code: 1, result: Some(json!({"error": error})) }
                }),
                _ = heartbeat.tick() => out.stderr("Waiting for the rolling upgrade operation"),
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut terminate = signal(SignalKind::terminate()).unwrap_or_else(|error| {
        eprintln!("{NAME}: could not listen for SIGTERM: {error}");
        std::process::exit(1);
    });
    let mut interrupt = signal(SignalKind::interrupt()).unwrap_or_else(|error| {
        eprintln!("{NAME}: could not listen for SIGINT: {error}");
        std::process::exit(1);
    });
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {},
            _ = interrupt.recv() => {},
        }
        STOPPING.store(true, Ordering::Relaxed);
    });
    let exit = run_with_host(NAME, env!("CARGO_PKG_VERSION"), |init, host| Upgrade {
        host,
        state: PathBuf::from(&init.paths.state),
    })
    .await;
    if let Exit::Refused(reason) = exit {
        eprintln!("{NAME}: {reason}");
        std::process::exit(1);
    }
}
