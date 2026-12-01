mod admission;
mod gate_service;
mod verbs;

use std::fs::File;
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use admission::{Admission, HoldStatus, Store};
use async_trait::async_trait;
use gate_service::{GateService, Machine};
use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::floors::Evaluator;
use oxidepm_adapter_guard::gate::Gate;
use oxidepm_adapter_guard::ledger::protect::Protection;
use oxidepm_adapter_guard::ledger::{self, Ledger, Report as LedgerReport};
use oxidepm_adapter_guard::sample::ProcSampler;
use oxidepm_adapter_guard::state::State;
use oxidepm_adapter_guard::Clock;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Output, Service};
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
    status: watch::Sender<Arc<Machine>>,
    writer: watch::Receiver<Option<Arc<File>>>,
}

impl Monitor {
    async fn run(mut self, period: Duration) {
        // Keep the directory lock while a blocking sample can still commit state.
        if self.writer.wait_for(Option::is_some).await.is_err() {
            return;
        }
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
                self.status.send_replace(Arc::new(Machine {
                    status: self.evaluator.status(),
                    sampled_at: Some(Instant::now()),
                }));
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
    gate: Arc<GateService>,
    gate_timer: JoinHandle<()>,
    store: Store,
    writer: watch::Receiver<Option<Arc<File>>>,
    status: watch::Receiver<Arc<Machine>>,
    holds: watch::Receiver<HoldStatus>,
    wake: Arc<Notify>,
    monitor: JoinHandle<()>,
    admission: JoinHandle<()>,
    ledger: watch::Receiver<LedgerReport>,
    ledger_roots: Vec<String>,
    protection: Arc<Protection>,
    reclaim_min_age_days: u32,
    ledger_stop: Mutex<Option<ledger::StopHandle>>,
}

#[async_trait]
impl Service for Guard {
    async fn event(self: Arc<Self>, event: EventParams) {
        if event.family == "lifecycle" {
            self.wake.notify_one();
            self.gate.wake.notify_one();
        }
    }

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        if !call.dry_run {
            self.gate.wake.notify_one();
        }
        verbs::dispatch(&self, call, out).await
    }

    async fn shutdown(self: Arc<Self>) {
        self.ledger_stop.lock().unwrap().take();
        self.monitor.abort();
        self.gate_timer.abort();
        self.admission.abort();
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host("guard", env!("CARGO_PKG_VERSION"), |init, host| {
        let state_dir = Path::new(&init.paths.state);
        let mut config = Config::load(state_dir).unwrap_or_else(|error| refuse(error));
        let state = State::read(state_dir)
            .unwrap_or_else(|error| refuse(format_args!("state.json: {error}")));
        let ledger_config = std::mem::take(&mut config.ledger);
        let protection = Arc::new(Protection::new(
            &config.protected_paths,
            &config.protected_names,
        ));
        let ledger_roots: Vec<String> = ledger_config
            .read_paths()
            .iter()
            .map(|root| root.display().to_string())
            .collect();
        let ledger = Ledger::open_with_protection(
            state_dir,
            &ledger_config,
            protection.clone(),
            Instant::now(),
        );
        let (ledger_report, ledger_status) = watch::channel(ledger.report());
        let (ledger_stop, ledger_stopped) = mpsc::channel();
        let ledger_period = Duration::from_secs(u64::from(ledger_config.tick_seconds));
        let evaluator = Evaluator::new(&config, state.snapshot(), &SystemClock)
            .unwrap_or_else(|error| refuse(error));
        let store = Store {
            dir: state_dir.to_owned(),
            state: Arc::new(Mutex::new(state)),
        };
        let (sender, status) = watch::channel(Arc::new(Machine {
            status: evaluator.status(),
            sampled_at: None,
        }));
        let gate = Gate::read(state_dir, &config)
            .unwrap_or_else(|error| refuse(format_args!("gate.json: {error}")));
        let gate = Arc::new(GateService::new(
            gate,
            store.clone(),
            status.clone(),
            config.sample_interval_seconds,
            config.gate.job_log_bytes,
        ));
        let (write_permit, writer) = watch::channel(None);
        let monitor = Monitor {
            sampler: ProcSampler::new(std::mem::take(&mut config.mounts)),
            evaluator,
            store: store.clone(),
            status: sender,
            writer: writer.clone(),
        };
        let period = Duration::from_secs(u64::from(config.sample_interval_seconds));
        let hold_period = Duration::from_millis(u64::from(config.hold_sync_interval_ms));
        let (hold_status, holds) = watch::channel(HoldStatus::default());
        let wake = Arc::new(Notify::new());
        let admission = Admission {
            host,
            store: store.clone(),
            tags: std::mem::take(&mut config.tags),
            wake: wake.clone(),
            status: hold_status,
        };
        let ledger_writer = writer.clone();
        let ledger_enabled = !ledger_roots.is_empty();
        tokio::spawn(async move {
            let mut writer = ledger_writer;
            if !ledger_enabled || writer.wait_for(Option::is_some).await.is_err() {
                return;
            }
            // One dedicated thread, so lowering its priority leaves other work alone.
            let spawned = std::thread::Builder::new()
                .name("guard-ledger".into())
                .spawn(move || {
                    ledger::run(ledger, ledger_period, ledger_stopped, |report| {
                        ledger_report.send_replace(report);
                    })
                });
            if let Err(error) = spawned {
                eprintln!("guard: could not start the disk ledger: {error}");
            }
        });
        let gate_period = Duration::from_millis(config.gate.tick_ms as u64);
        let gate_timer = tokio::spawn(gate.clone().run(writer.clone(), gate_period));
        Guard {
            gate: gate.clone(),
            gate_timer,
            ledger: ledger_status,
            ledger_roots,
            protection,
            reclaim_min_age_days: ledger_config.leftovers.min_age_days,
            ledger_stop: Mutex::new(Some(ledger_stop)),
            store,
            writer,
            status,
            holds,
            wake,
            monitor: tokio::spawn(monitor.run(period)),
            admission: tokio::spawn(async move {
                match admission.acquire_state().await {
                    Ok(Some(lock)) => {
                        // The previous service may have committed tickets or yields while we waited.
                        if let Err(error) = gate.reload(&config) {
                            eprintln!("guard: could not load gate.json: {error}");
                            return;
                        }
                        write_permit.send_replace(Some(Arc::new(lock)));
                        admission.run(hold_period).await;
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("guard: could not open state for writing: {error}"),
                }
            }),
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
