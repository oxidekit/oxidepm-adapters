use std::future::{ready, Future};
use std::pin::Pin;
use std::sync::Arc;

use oxidepm_adapter_kit::actor::{require_human, require_live};
use oxidepm_adapter_kit::approval::{kind, ApprovalClient, ApprovalError};
use oxidepm_adapter_kit::audit::audit_note;
use oxidepm_adapter_kit::scrub::digest_hex;
use oxidepm_adapter_kit::state::StateDir;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use serde_json::{json, Value};

const SUBJECT: &str = "sample release";
const PAYLOAD: &[u8] = b"sample contents";

struct Probe {
    host: Host,
    name: String,
    state: StateDir,
}

impl Probe {
    async fn handle(
        &self,
        call: &InvokeParams,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        // Record delivery independently of the actor check.
        self.state.write_private("entered", b"yes")?;
        require_human(&call.actor)?;
        require_live(call)?;

        let approvals = ApprovalClient::new(&self.host, &self.name);
        let kind = kind("probe", "publish");
        let digest = digest_hex(PAYLOAD);
        let approval = match call.argv.as_slice() {
            [] => {
                audit_note(&self.host, "The probe checked a sample action.").await?;
                return Ok(json!({"actor": call.actor.class}));
            }
            [op] if op == "request" => {
                approvals
                    .request(&kind, SUBJECT, "Approve the sample release.", &digest, 120)
                    .await?
            }
            [op, id] if op == "show" => approvals.show(id).await?,
            [op, id] if op == "cancel" => approvals.cancel(id).await?,
            [op, id, digest] if op == "consume" => {
                approvals.consume(id, &kind, SUBJECT, digest).await?
            }
            _ => return Err("unknown probe command".into()),
        };
        Ok(serde_json::to_value(approval)?)
    }
}

type ServiceFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl Service for Probe {
    fn event<'a>(self: Arc<Self>, _event: EventParams) -> ServiceFuture<'a, ()>
    where
        Self: 'a,
    {
        Box::pin(ready(()))
    }

    fn invoke<'a>(
        self: Arc<Self>,
        call: InvokeParams,
        _out: Output,
    ) -> ServiceFuture<'a, InvokeResult>
    where
        Self: 'a,
    {
        Box::pin(async move {
            match self.handle(&call).await {
                Ok(result) => InvokeResult {
                    exit_code: 0,
                    result: Some(result),
                },
                Err(error) => {
                    let code = error
                        .downcast_ref::<ApprovalError>()
                        .and_then(ApprovalError::code);
                    InvokeResult {
                        exit_code: 1,
                        result: Some(json!({"code": code, "message": error.to_string()})),
                    }
                }
            }
        })
    }

    fn shutdown<'a>(self: Arc<Self>) -> ServiceFuture<'a, ()>
    where
        Self: 'a,
    {
        Box::pin(ready(()))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let name = std::env::args()
        .next()
        .expect("adapter name from the launcher");
    assert!(matches!(name.as_str(), "kit-probe" | "kit-peer"));
    let exit = run_with_host(&name, env!("CARGO_PKG_VERSION"), |init, host| {
        let state = StateDir::open(&init.paths.state).expect("open fixture state");
        state
            .write_private("started", b"yes")
            .expect("mark startup");
        Probe {
            host,
            name: name.clone(),
            state,
        }
    })
    .await;
    if let Exit::Refused(message) = exit {
        eprintln!("{message}");
        std::process::exit(1);
    }
}
