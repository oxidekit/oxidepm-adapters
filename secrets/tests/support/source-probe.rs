#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_kit::actor::require_human;
use oxidepm_adapter_kit::approval::ApprovalClient;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use oxidepm_adapter_secrets::{Error, Policy, State, Target};
use serde_json::json;

struct Probe(Result<State, Error>, Host);

#[async_trait]
impl Service for Probe {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, params: InvokeParams, _out: Output) -> InvokeResult {
        if let [verb, digest] = params.argv.as_slice() {
            if verb == "request-approval" {
                if require_human(&params.actor).is_err() {
                    return InvokeResult {
                        exit_code: 1,
                        result: None,
                    };
                }
                return match ApprovalClient::new(&self.1, "secrets-source-probe")
                    .request(
                        "secrets.use",
                        "Build for run",
                        "Read fixture metadata",
                        digest,
                        90,
                    )
                    .await
                {
                    Ok(approval) => InvokeResult {
                        exit_code: 0,
                        result: Some(json!({"id": approval.id})),
                    },
                    Err(_) => InvokeResult {
                        exit_code: 1,
                        result: None,
                    },
                };
            }
        }
        let outcome: Result<bool, &'static str> = (|| {
            require_human(&params.actor).map_err(|_| "human_required")?;
            let state = self.0.as_ref().map_err(|error| error.code())?;
            let policy = Policy::load(state).map_err(|error| error.code())?;
            let target = Target::App {
                name: "sample",
                tags: &[],
            };
            let value = policy
                .read_envfile("Sample", "fixture", target)
                .map_err(|error| error.code())?;
            Ok(value.len() == b"SYNTHETIC_LOCAL_VALUE".len())
        })();
        match outcome {
            Ok(matches) => InvokeResult {
                exit_code: 0,
                result: Some(json!({"matches": matches})),
            },
            Err(code) => InvokeResult {
                exit_code: 1,
                result: Some(json!({"code": code})),
            },
        }
    }

    async fn shutdown(self: Arc<Self>) {}
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host(
        "secrets-source-probe",
        env!("CARGO_PKG_VERSION"),
        |init, host| Probe(State::open(Path::new(&init.paths.state)), host),
    )
    .await;
    if let Exit::Refused(_) = exit {
        std::process::exit(1);
    }
}
