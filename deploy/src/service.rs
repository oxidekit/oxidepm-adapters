use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs_remote::legacy::{invoke, SystemSsh};
use oxidepm_adapter_sdk::{Output, Service};

const NOTICE: &str = "deploy and diff are replaced by `oxidepm runs-remote deploy` and `oxidepm runs-remote diff`; this alias is removed in 0.6.0";

pub struct Deploy;

#[async_trait]
impl Service for Deploy {
    async fn event(self: Arc<Self>, _: EventParams) {}
    async fn shutdown(self: Arc<Self>) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let alias = matches!(call.verb.as_str(), "deploy" | "diff");
        if alias {
            out.stderr(NOTICE);
        }
        let mut reply = invoke(&SystemSsh, call, &mut |stream, text| match stream {
            OutputStream::Stdout => out.stdout(text),
            OutputStream::Stderr | OutputStream::Status => out.stderr(text),
        })
        .await;
        if alias {
            if let Some(result) = &mut reply.result {
                result["notice"] = NOTICE.into();
            }
        }
        reply
    }
}
