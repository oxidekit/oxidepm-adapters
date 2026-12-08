#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{
    EventParams, InvokeParams, InvokeResult, ProviderSecretParams, ProviderSecretResult,
};
use oxidepm_adapter_proto::ErrorObject;
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use oxidepm_adapter_secrets::{Error, SecretsService, State};
use serde_json::json;

struct Adapter {
    secrets: SecretsService,
    host: Host,
}

#[async_trait]
impl Service for Adapter {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let result = if call.verb == "secrets" {
            self.secrets.invoke(&self.host, &call, &out).await
        } else {
            Err(Error::InvalidCommand)
        };
        match result {
            Ok(value) => {
                out.stdout(format!("{value}\n"));
                // An approved command that failed or timed out fails the verb too.
                let failed = value.get("exit_code").is_some_and(|code| *code != 0);
                InvokeResult {
                    exit_code: i32::from(failed),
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

    async fn provider_secret(
        self: Arc<Self>,
        params: ProviderSecretParams,
    ) -> Result<ProviderSecretResult, ErrorObject> {
        self.secrets.resolve_secret(&self.host, params).await
    }

    async fn shutdown(self: Arc<Self>) {}
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host("secrets", env!("CARGO_PKG_VERSION"), |init, host| Adapter {
        secrets: SecretsService::new(State::open(Path::new(&init.paths.state))),
        host,
    })
    .await;
    if let Exit::Refused(_) = exit {
        eprintln!("The secrets service could not start.");
        std::process::exit(1);
    }
}
