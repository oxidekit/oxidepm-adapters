#![forbid(unsafe_code)]

use std::sync::Arc;

use async_trait::async_trait;
use oxidepm_adapter_privilege_rules::DraftService;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Output, Service};
use oxidepm_time::Timestamp;

use tokio::{
    sync::Mutex,
    task::JoinHandle,
    time::{interval, MissedTickBehavior},
};

struct Adapter {
    service: Arc<DraftService>,
    audit_timer: Mutex<Option<JoinHandle<()>>>,
}

impl Adapter {
    fn new(service: DraftService) -> Self {
        let service = Arc::new(service);
        let audit_timer = service.audit_interval().map(|period| {
            let service = Arc::clone(&service);
            tokio::spawn(async move {
                let mut ticks = interval(period);
                ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
                loop {
                    ticks.tick().await;
                    service.audit_tick(Timestamp::now()).await;
                }
            })
        });
        Self {
            service,
            audit_timer: Mutex::new(audit_timer),
        }
    }
}

#[async_trait]
impl Service for Adapter {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let response = self.service.handle(&call, Timestamp::now()).await;
        if let Some(value) = &response.result {
            if response.exit_code == 0 {
                if let Some(text) = value["instructions"]
                    .as_str()
                    .or_else(|| value["display"].as_str())
                {
                    out.stdout(format!("{text}\n"));
                } else {
                    out.stdout(format!("{value}\n"));
                }
            } else if let Some(message) = value["message"].as_str() {
                out.stderr(format!("{message}\n"));
            }
        }
        response
    }

    async fn shutdown(self: Arc<Self>) {
        if let Some(timer) = self.audit_timer.lock().await.take() {
            timer.abort();
            let _ = timer.await;
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host(
        "privilege-rules",
        env!("CARGO_PKG_VERSION"),
        |init, host| {
            Adapter::new(DraftService::with_host(
                init.paths.state.clone().into(),
                host,
            ))
        },
    )
    .await;
    if let Exit::Refused(_) = exit {
        eprintln!("The privilege rules service could not start.");
        std::process::exit(1);
    }
}
