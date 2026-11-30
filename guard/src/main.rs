use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::floors::{Evaluator, Status};
use oxidepm_adapter_guard::sample::ProcSampler;
use oxidepm_adapter_guard::state::State;
use oxidepm_adapter_guard::Clock;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run, Exit, Output, Service};
use serde_json::json;
use tokio::sync::watch;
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
    state_dir: PathBuf,
    state: State,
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
                if let Err(error) = self.state.expire_holds(&self.state_dir, Utc::now()) {
                    eprintln!("guard: could not record hold expiry: {error}");
                }
                self.evaluator.refresh(&SystemClock, &self.sampler);
                if let Err(error) = self.state.save(&self.state_dir, self.evaluator.snapshot()) {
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
    monitor: JoinHandle<()>,
}

#[async_trait]
impl Service for Guard {
    async fn event(self: Arc<Self>, _event: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
        let message = match (call.verb.as_str(), args.as_slice()) {
            ("guard", ["status"] | ["status", "--json"]) => {
                let status = json!(&*self.status.borrow());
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
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run("guard", env!("CARGO_PKG_VERSION"), |init| {
        let state_dir = Path::new(&init.paths.state);
        let config = Config::load(state_dir).unwrap_or_else(|error| refuse(error));
        let state = State::open(state_dir)
            .unwrap_or_else(|error| refuse(format_args!("state.json: {error}")));
        let evaluator = Evaluator::new(&config, state.snapshot(), &SystemClock)
            .unwrap_or_else(|error| refuse(error));
        let (sender, status) = watch::channel(evaluator.status());
        let monitor = Monitor {
            sampler: ProcSampler::new(config.mounts),
            evaluator,
            state_dir: state_dir.to_owned(),
            state,
            status: sender,
        };
        let period = Duration::from_secs(u64::from(config.sample_interval_seconds));
        Guard {
            status,
            monitor: tokio::spawn(monitor.run(period)),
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
