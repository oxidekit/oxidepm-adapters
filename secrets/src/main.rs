#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run, Exit, Output, Service};
use oxidepm_adapter_secrets::{Error, SecretsService, State};
use serde_json::json;

struct Adapter(SecretsService);

#[async_trait]
impl Service for Adapter {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let args = call.argv.iter().map(String::as_str).collect::<Vec<_>>();
        let result = if call.verb == "secrets" {
            self.0.handle(&call.actor, &args)
        } else {
            Err(Error::InvalidCommand)
        };
        match result {
            Ok(value) => {
                out.stdout(format!("{value}\n"));
                InvokeResult {
                    exit_code: 0,
                    result: Some(value),
                }
            }
            Err(error) => {
                out.stderr(format!("{error}\n"));
                InvokeResult {
                    exit_code: 1,
                    result: Some(json!({"code":error.code(),"message":error.to_string()})),
                }
            }
        }
    }

    async fn shutdown(self: Arc<Self>) {}
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run("secrets", env!("CARGO_PKG_VERSION"), |init| {
        Adapter(SecretsService::new(State::open(Path::new(
            &init.paths.state,
        ))))
    })
    .await;
    if let Exit::Refused(_) = exit {
        eprintln!("The secrets service could not start.");
        std::process::exit(1);
    }
}
