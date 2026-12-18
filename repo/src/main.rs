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
            if let Err(error) = require_human(&call.actor) {
                return Reply::Gate(Err(error.to_string()));
            }
            let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
            if let Some(bundle) = args.strip_prefix(&["bundle"]) {
                if let Err(error) = require_live(&call) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use oxidepm_adapter_proto::limits::Limits;
    use oxidepm_adapter_proto::manifest::Kind;
    use oxidepm_adapter_proto::messages::{
        method, Grant, InitPaths, InitializeParams, NameVersion,
    };
    use oxidepm_adapter_proto::permissions::{HostLevel, HostScope};
    use oxidepm_adapter_proto::{AsyncFrameReader, Frame, Read};
    use oxidepm_adapter_sdk::run_session_on;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn direct_ai_actor_is_refused_for_frozen_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("repo-session.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let sock_clone = sock.clone();
        let state_dir = dir.path().to_path_buf();
        let adapter = tokio::spawn(async move {
            run_session_on(
                &sock_clone,
                "tok",
                "repo",
                env!("CARGO_PKG_VERSION"),
                |_, host| Adapter {
                    commands: RepoCommands::new(&state_dir),
                    host,
                },
            )
            .await
        });

        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut hello = String::new();
        reader.read_line(&mut hello).await.unwrap();
        let mut frames = AsyncFrameReader::new(reader, Limits::PROTOCOL_1.max_line * 2);

        let init = Frame::request(
            1,
            method::INITIALIZE,
            &InitializeParams {
                protocols: vec![1],
                host: NameVersion {
                    name: "oxidepmd".into(),
                    version: "0.5.0".into(),
                },
                adapter: NameVersion {
                    name: "repo".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                },
                kind: Kind::Service,
                grant: Grant {
                    level: HostLevel::Read,
                    scope: HostScope::OptedIn,
                },
                paths: InitPaths {
                    state: dir.path().to_string_lossy().into_owned(),
                },
                limits: Limits::PROTOCOL_1.for_initialize(),
            },
        )
        .unwrap();
        write.write_all(&init.encode()).await.unwrap();
        let Read::Frame(Frame::Response { id: 1, .. }) = frames.read_frame().await.unwrap() else {
            panic!("expected initialize response");
        };

        for (id, sub) in [(2u64, "frozen"), (3u64, "size")] {
            let call = Frame::request(
                id,
                method::COMMAND_INVOKE,
                &json!({
                    "verb": "repo",
                    "argv": [sub, "example"],
                    "cwd": "/",
                    "actor": { "class": "ai", "label": "ai:demo" },
                    "tty": false
                }),
            )
            .unwrap();
            write.write_all(&call.encode()).await.unwrap();
            loop {
                match frames.read_frame().await.unwrap() {
                    Read::Frame(Frame::Notification { .. }) => continue,
                    Read::Frame(Frame::Response { id: rid, result }) if rid == id => {
                        let res: InvokeResult =
                            oxidepm_adapter_proto::from_params(&result).unwrap();
                        assert_eq!(res.exit_code, 2, "{sub}: {res:?}");
                        let msg = res
                            .result
                            .as_ref()
                            .and_then(|v| v["message"].as_str())
                            .unwrap_or("");
                        assert!(
                            msg.to_ascii_lowercase().contains("human"),
                            "{sub} expected human-only refusal, got {msg:?}"
                        );
                        break;
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        }

        let shutdown = Frame::request(4, method::SHUTDOWN, &json!({})).unwrap();
        write.write_all(&shutdown.encode()).await.unwrap();
        let _ = frames.read_frame().await;
        let _ = adapter.await.unwrap();
    }
}
