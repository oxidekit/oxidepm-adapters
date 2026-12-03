use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run, Exit, Output, Service};
use serde_json::json;

const NAME: &str = "runs-remote";
const USAGE: &str = "Usage: oxidepm [--dry-run] runs-remote <deploy|diff> HOST [OPTIONS]";

struct RunsRemote;

#[async_trait]
impl Service for RunsRemote {
    async fn event(self: Arc<Self>, _: EventParams) {}
    async fn shutdown(self: Arc<Self>) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        if matches!(call.argv.as_slice(), [flag] if flag == "--help" || flag == "-h") {
            out.stdout(USAGE);
            return InvokeResult {
                exit_code: 0,
                result: Some(json!({"usage": USAGE})),
            };
        }
        out.stderr(USAGE);
        InvokeResult {
            exit_code: 2,
            result: Some(json!({"error": "A subcommand is required"})),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Exit::Refused(reason) = run(NAME, env!("CARGO_PKG_VERSION"), |_| RunsRemote).await {
        eprintln!("{NAME}: {reason}");
        std::process::exit(1);
    }
}
