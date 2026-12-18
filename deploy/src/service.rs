use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs_remote::legacy::{invoke, SystemSsh};
use oxidepm_adapter_sdk::{Output, Service};

const NOTICE: &str = "deploy and diff are replaced by `oxidepm runs-remote deploy` and `oxidepm runs-remote diff`; this alias is removed in 0.7.0";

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

#[cfg(test)]
mod tests {
    use super::NOTICE;
    use serde_json::Value;

    #[test]
    fn notice_does_not_claim_removal_in_current_version() {
        let current = format!("removed in {}", env!("CARGO_PKG_VERSION"));
        assert!(
            !NOTICE.contains(&current),
            "notice claims removal in current package version: {NOTICE}"
        );
        assert!(NOTICE.contains("removed in 0.7.0"), "{NOTICE}");
    }

    #[test]
    fn manifest_classifies_deploy_as_dangerous_writing_with_fs_enforcement() {
        let manifest: Value =
            serde_json::from_str(include_str!("../manifest.json")).expect("valid manifest JSON");
        let deploy = manifest["provides"]["verbs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|verb| verb["name"] == "deploy")
            .expect("deploy verb");
        assert_eq!(deploy["tier"], "dangerous");
        assert_eq!(deploy["writes"], true);
        let required: Vec<&str> = manifest["permissions"]["requires_enforcement"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(required.contains(&"fs_read"), "{required:?}");
        assert!(required.contains(&"fs_write"), "{required:?}");
    }
}
