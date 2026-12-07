#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_kit::actor::{require_human, require_live};
use oxidepm_adapter_kit::audit::audit_note;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_repo::{BundleOutcome, RepoCommands};
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use serde_json::{json, Value};

struct Adapter {
    commands: RepoCommands,
    host: Host,
}

enum Reply {
    Gate(Result<Value, String>),
    Bundle(BundleOutcome),
}

#[async_trait]
impl Service for Adapter {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let json = call.argv.iter().any(|arg| arg == "--json");
        if call.verb == "repo" && call.argv.first().map(String::as_str) == Some("ci") {
            let args: Vec<_> = call.argv.iter().skip(1).map(String::as_str).collect();
            let outcome = self.commands.ci(&call.actor, call.dry_run, &args).await;
            if audit_note(&self.host, &outcome.audit).await.is_err() {
                let message = "could not record the CI audit note";
                out.stderr(format!("audit_failed: {message}\n"));
                return InvokeResult {
                    exit_code: 2,
                    result: Some(json!({
                        "schema": 1,
                        "ok": false,
                        "code": "audit_failed",
                        "message": message,
                    })),
                };
            }
            return match outcome.result {
                Ok(value) => {
                    let rendered = if json {
                        format!("{value}\n")
                    } else {
                        render_ci_summary(&value)
                    };
                    write_output(&out, &rendered);
                    InvokeResult {
                        exit_code: 0,
                        result: Some(value),
                    }
                }
                Err(error) => {
                    out.stderr(format!("{}: {}\n", error.code, error.message));
                    InvokeResult {
                        exit_code: 2,
                        result: Some(error.to_json()),
                    }
                }
            };
        }

        let commands = Arc::clone(&self);
        let result = tokio::task::spawn_blocking(move || {
            if call.verb != "repo" {
                return Reply::Gate(Err("unknown repository command".into()));
            }
            let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
            if let Some(bundle) = args.strip_prefix(&["bundle"]) {
                if let Err(error) = require_human(&call.actor).and_then(|()| require_live(&call)) {
                    return Reply::Gate(Err(error.to_string()));
                }
                Reply::Bundle(commands.commands.bundle(bundle))
            } else {
                Reply::Gate(commands.commands.gates(&args))
            }
        })
        .await
        .unwrap_or_else(|_| Reply::Gate(Err("repository check did not finish".into())));

        match result {
            Reply::Gate(Ok(value)) => {
                let rendered = if json {
                    format!("{value}\n")
                } else {
                    let verdict = if value["ok"] == true {
                        "passed"
                    } else {
                        "violations found"
                    };
                    format!("Repository check: {verdict}\n{value}\n")
                };
                write_output(&out, &rendered);
                InvokeResult {
                    exit_code: 0,
                    result: Some(value),
                }
            }
            Reply::Gate(Err(error)) => {
                out.stderr(format!("{error}\n"));
                InvokeResult {
                    exit_code: 2,
                    result: Some(json!({"message": error})),
                }
            }
            Reply::Bundle(outcome) => {
                let value = if audit_note(&self.host, &outcome.audit).await.is_ok() {
                    outcome.verdict
                } else {
                    json!({"schema":1, "ok":false, "code":"BAD_FORMAT",
                        "details":["could not record the bundle audit note"]})
                };
                write_output(&out, &format!("{value}\n"));
                InvokeResult {
                    exit_code: i32::from(value["ok"] != true),
                    result: Some(value),
                }
            }
        }
    }

    async fn shutdown(self: Arc<Self>) {}
}

fn render_ci_summary(value: &Value) -> String {
    if value["dry_run"] == true {
        return format!(
            "CI watcher dry run: {} {} ({})\n{value}\n",
            value["repository"].as_str().unwrap_or(""),
            value["branch"].as_str().unwrap_or(""),
            value["host"].as_str().unwrap_or(""),
        );
    }
    let conclusion = value["conclusion"]
        .as_str()
        .or_else(|| value["status"].as_str())
        .unwrap_or("unknown");
    format!(
        "CI watcher ({}): {conclusion}\n{value}\n",
        value["repository"].as_str().unwrap_or(""),
    )
}

fn write_output(out: &Output, mut text: &str) {
    let limit = oxidepm_adapter_proto::limits::Limits::PROTOCOL_1.invoke_output_frame;
    while !text.is_empty() {
        let (chunk, rest) = text.split_at(text.floor_char_boundary(limit));
        out.stdout(chunk);
        text = rest;
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host("repo", env!("CARGO_PKG_VERSION"), |init, host| Adapter {
        commands: RepoCommands::new(Path::new(&init.paths.state)),
        host,
    })
    .await;
    if let Exit::Refused(error) = exit {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
