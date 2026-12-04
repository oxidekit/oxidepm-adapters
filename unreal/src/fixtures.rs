use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::Output;
use serde_json::json;

const USAGE: &str = "usage: unreal-fixture run SPEC";

pub fn invoke(call: &InvokeParams, out: &Output) -> InvokeResult {
    if matches!(call.argv.as_slice(), [flag] if flag == "--help" || flag == "-h") {
        out.stdout(USAGE);
        return InvokeResult {
            exit_code: 0,
            result: Some(json!({ "usage": USAGE })),
        };
    }
    out.stderr(format!("{USAGE}\n"));
    InvokeResult {
        exit_code: 2,
        result: Some(json!({ "ok": false, "error": USAGE })),
    }
}
