#![forbid(unsafe_code)]

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use oxidepm_adapter_privilege_rules::DraftService;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run, Exit, Output, Service};

struct Adapter(DraftService);

#[async_trait]
impl Service for Adapter {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let response = self.0.handle(&call, Utc::now());
        if let Some(value) = &response.result {
            if response.exit_code == 0 {
                out.stdout(format!("{value}\n"));
            } else if let Some(message) = value["message"].as_str() {
                out.stderr(format!("{message}\n"));
            }
        }
        response
    }

    async fn shutdown(self: Arc<Self>) {}
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run("privilege-rules", env!("CARGO_PKG_VERSION"), |init| {
        Adapter(DraftService::new(init.paths.state.clone().into()))
    })
    .await;
    if let Exit::Refused(_) = exit {
        eprintln!("The privilege rules service could not start.");
        std::process::exit(1);
    }
}
