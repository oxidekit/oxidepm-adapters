//! Resident explainer entry point.

mod background;
mod daily;
mod verbs;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use oxidepm_adapter_explainer::Config;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Output, Service};
use serde_json::json;

struct ExplainerService {
    state: PathBuf,
    config: Mutex<Config>,
    background: background::Background,
}

impl ExplainerService {
    fn prepare(&self, call: &InvokeParams) -> Result<verbs::Invocation, verbs::Refusal> {
        if call.verb == "advise" {
            return verbs::prepare_advice(&self.state, &call.argv, &call.actor.class)
                .map(verbs::Invocation::Answer);
        }
        if call.verb != "explain" {
            return Err(verbs::Refusal {
                code: 2,
                message: "unknown explainer verb".into(),
            });
        }
        let config = {
            let mut loaded = self
                .config
                .lock()
                .map_err(|_| verbs::Refusal::denied("explainer settings are unavailable"))?;
            *loaded = Config::load(&self.state)?;
            loaded.clone()
        };
        let invocation = verbs::prepare(
            &self.state,
            config,
            &call.argv,
            &call.actor.class,
            call.dry_run,
        )?;
        match invocation {
            verbs::Invocation::Queue(pending) => self
                .background
                .queue(pending)
                .map(verbs::Invocation::Answer),
            invocation => Ok(invocation),
        }
    }
}

#[async_trait]
impl Service for ExplainerService {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let reply = match tokio::task::spawn_blocking(move || self.prepare(&call)).await {
            Ok(Ok(verbs::Invocation::Answer(reply))) => Ok(reply),
            Ok(Ok(verbs::Invocation::Run(run))) => run.execute().await,
            Ok(Ok(verbs::Invocation::Daily(daily))) => Ok(daily.execute().await),
            Ok(Ok(verbs::Invocation::Queue(_))) => {
                unreachable!("the service handles queue requests during preparation")
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(verbs::Refusal::denied(
                "the explainer command could not finish",
            )),
        };
        match reply {
            Ok(reply) => {
                out.stdout(reply.text);
                InvokeResult {
                    exit_code: 0,
                    result: Some(reply.data),
                }
            }
            Err(error) => {
                out.stderr(format!("{}\n", error.message));
                InvokeResult {
                    exit_code: error.code,
                    result: Some(json!({"error": error.message})),
                }
            }
        }
    }

    async fn shutdown(self: Arc<Self>) {
        self.background.shutdown().await;
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host("explainer", env!("CARGO_PKG_VERSION"), |init, _| {
        let state = PathBuf::from(&init.paths.state);
        let config = Mutex::new(Config::load(&state).unwrap_or_default());
        ExplainerService {
            state,
            config,
            background: background::Background::new(),
        }
    })
    .await;
    if let Exit::Refused(reason) = exit {
        eprintln!("explainer: {reason}");
        std::process::exit(1);
    }
}
