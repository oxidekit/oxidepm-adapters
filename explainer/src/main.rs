//! Resident explainer entry point.

use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Output, Service};

struct ExplainerService;

#[async_trait]
impl Service for ExplainerService {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, _call: InvokeParams, out: Output) -> InvokeResult {
        out.stderr("unknown explainer command\n");
        InvokeResult {
            exit_code: 2,
            result: None,
        }
    }

    async fn shutdown(self: Arc<Self>) {}
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host("explainer", "0.5.0-rc.3", |_, _| ExplainerService).await;
    if let Exit::Refused(reason) = exit {
        eprintln!("explainer: {reason}");
        std::process::exit(1);
    }
}
