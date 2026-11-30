mod admission;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use admission::{Admission, HoldStatus, Store};
use async_trait::async_trait;
use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::floors::{Evaluator, Status};
use oxidepm_adapter_guard::sample::ProcSampler;
use oxidepm_adapter_guard::state::State;
use oxidepm_adapter_guard::Clock;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Output, Service};
use serde_json::json;
use tokio::sync::{watch, Notify};
use tokio::task::{self, JoinHandle};
use tokio::time::{self, MissedTickBehavior};

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

struct Monitor {
    sampler: ProcSampler,
    evaluator: Evaluator,
    store: Store,
    status: watch::Sender<Status>,
}

impl Monitor {
    async fn run(mut self, period: Duration) {
        let mut timer = time::interval(period);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            // Mount queries and state writes may block. Keep the protocol responsive.
            match task::spawn_blocking(move || {
                self.evaluator.refresh(&SystemClock, &self.sampler);
                if let Err(error) = self
                    .store
                    .state
                    .lock()
                    .unwrap()
                    .save(&self.store.dir, self.evaluator.snapshot())
                {
                    eprintln!("guard: could not save state.json: {error}");
                }
                self.status.send_replace(self.evaluator.status());
                self
            })
            .await
            {
                Ok(monitor) => self = monitor,
                Err(error) => {
                    eprintln!("guard: sampling stopped: {error}");
                    return;
                }
            }
        }
    }
}

struct Guard {
    status: watch::Receiver<Status>,
    holds: watch::Receiver<HoldStatus>,
    wake: Arc<Notify>,
    monitor: JoinHandle<()>,
    admission: JoinHandle<()>,
}

#[async_trait]
impl Service for Guard {
    async fn event(self: Arc<Self>, event: EventParams) {
        if event.family == "lifecycle" {
            self.wake.notify_one();
        }
    }

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
        let message = match (call.verb.as_str(), args.as_slice()) {
            ("guard", ["status"] | ["status", "--json"]) => {
                let mut status = json!(&*self.status.borrow());
                let holds = self.holds.borrow();
                status["app_holds"] = json!(holds.app_holds);
                status["hold_issues"] = json!(holds.hold_issues);
                status["hold_sync_error"] = json!(holds.hold_sync_error);
                out.stdout(format!("{status}\n"));
                return InvokeResult {
                    exit_code: 0,
                    result: Some(status),
                };
            }
            ("guard", ["explain"]) => {
                let status = self.status.borrow();
                let mut text = String::new();
                for metric in status.metrics.values() {
                    text.push_str(&metric.reason);
                    text.push('\n');
                }
                out.stdout(text);
                return InvokeResult {
                    exit_code: 0,
                    result: None,
                };
            }
            ("guard", ["gate"] | ["gate", "--json"]) => {
                let status = self.status.borrow();
                let result = json!({ "slots": status.slots });
                let text = if args.len() == 2 {
                    format!("{result}\n")
                } else if status.slots.is_empty() {
                    "No slot pools configured.\n".to_owned()
                } else {
                    status
                        .slots
                        .iter()
                        .map(|(pool, slots)| format!("{pool} {slots}\n"))
                        .collect()
                };
                out.stdout(text);
                return InvokeResult {
                    exit_code: 0,
                    result: Some(result),
                };
            }
            ("guard", [command @ ("ledger" | "space" | "hold" | "yield"), ..]) => {
                format!("guard {command} is not available yet")
            }
            _ => "Usage: oxidepm guard status [--json] | explain | gate [--json]".to_string(),
        };
        out.stderr(format!("{message}\n"));
        InvokeResult {
            exit_code: 2,
            result: Some(json!({ "error": message })),
        }
    }

    async fn shutdown(self: Arc<Self>) {
        self.monitor.abort();
        self.admission.abort();
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host("guard", env!("CARGO_PKG_VERSION"), |init, host| {
        let state_dir = Path::new(&init.paths.state);
        let config = Config::load(state_dir).unwrap_or_else(|error| refuse(error));
        let state = State::open(state_dir)
            .unwrap_or_else(|error| refuse(format_args!("state.json: {error}")));
        let evaluator = Evaluator::new(&config, state.snapshot(), &SystemClock)
            .unwrap_or_else(|error| refuse(error));
        let store = Store {
            dir: state_dir.to_owned(),
            state: Arc::new(Mutex::new(state)),
        };
        let (sender, status) = watch::channel(evaluator.status());
        let monitor = Monitor {
            sampler: ProcSampler::new(config.mounts),
            evaluator,
            store: store.clone(),
            status: sender,
        };
        let period = Duration::from_secs(u64::from(config.sample_interval_seconds));
        let hold_period = Duration::from_millis(u64::from(config.hold_sync_interval_ms));
        let (hold_status, holds) = watch::channel(HoldStatus::default());
        let wake = Arc::new(Notify::new());
        let admission = Admission {
            host,
            store,
            tags: config.tags,
            wake: wake.clone(),
            status: hold_status,
        };
        Guard {
            status,
            holds,
            wake,
            monitor: tokio::spawn(monitor.run(period)),
            admission: tokio::spawn(admission.run(hold_period)),
        }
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
