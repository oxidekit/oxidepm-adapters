use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::state::State;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run, Exit, Output, Service};
use serde_json::json;

struct Guard;

#[async_trait]
impl Service for Guard {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
        let message = match (call.verb.as_str(), args.as_slice()) {
            ("guard", ["status"] | ["status", "--json"]) => {
                let status = json!({ "schema_version": 1 });
                out.stdout(format!("{status}\n"));
                return InvokeResult {
                    exit_code: 0,
                    result: Some(status),
                };
            }
            ("guard", ["explain"]) => {
                out.stdout("Guard has no decisions to explain.\n");
                return InvokeResult {
                    exit_code: 0,
                    result: None,
                };
            }
            ("guard", [command @ ("gate" | "ledger" | "space" | "hold" | "yield"), ..]) => {
                format!("guard {command} is not available yet")
            }
            _ => "Usage: oxidepm guard status [--json] | explain".to_string(),
        };
        out.stderr(format!("{message}\n"));
        InvokeResult {
            exit_code: 2,
            result: Some(json!({ "error": message })),
        }
    }

    async fn shutdown(self: Arc<Self>) {}
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run("guard", env!("CARGO_PKG_VERSION"), |init| {
        let state_dir = Path::new(&init.paths.state);
        if let Err(error) = Config::load(state_dir) {
            refuse(error);
        }
        if let Err(error) = State::open(state_dir) {
            refuse(format_args!("state.json: {error}"));
        }
        Guard
    })
    .await;
    if let Exit::Refused(reason) = exit {
        refuse(reason);
    }
}

fn refuse(reason: impl std::fmt::Display) -> ! {
    eprintln!("guard: {reason}");
    std::process::exit(1)
}
