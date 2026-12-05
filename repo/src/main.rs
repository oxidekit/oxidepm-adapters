#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_repo::RepoCommands;
use oxidepm_adapter_sdk::{run, Exit, Output, Service};
use serde_json::{json, Value};

struct Adapter(RepoCommands);

#[async_trait]
impl Service for Adapter {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let json = call.argv.iter().any(|arg| arg == "--json");
        let result = tokio::task::spawn_blocking(move || {
            if call.verb != "repo" {
                return Err("unknown repository command".into());
            }
            let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
            self.0.gates(&args)
        })
        .await
        .unwrap_or_else(|_| Err("repository check did not finish".into()));

        match result {
            Ok(value) => {
                let rendered = if json {
                    format!("{value}\n")
                } else {
                    describe(&value)
                };
                write_output(&out, &rendered);
                InvokeResult {
                    exit_code: 0,
                    result: Some(value),
                }
            }
            Err(error) => {
                out.stderr(format!("{error}\n"));
                InvokeResult {
                    exit_code: 2,
                    result: Some(json!({"message": error})),
                }
            }
        }
    }

    async fn shutdown(self: Arc<Self>) {}
}

fn write_output(out: &Output, mut text: &str) {
    let limit = oxidepm_adapter_proto::limits::Limits::PROTOCOL_1.invoke_output_frame;
    while !text.is_empty() {
        let (chunk, rest) = text.split_at(text.floor_char_boundary(limit));
        out.stdout(chunk);
        text = rest;
    }
}

fn describe(value: &Value) -> String {
    let verdict = if value["ok"] == true {
        "passed"
    } else {
        "violations found"
    };
    format!("Repository check: {verdict}\n{value}\n")
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run("repo", env!("CARGO_PKG_VERSION"), |init| {
        Adapter(RepoCommands::new(Path::new(&init.paths.state)))
    })
    .await;
    if let Exit::Refused(error) = exit {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
