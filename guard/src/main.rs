mod admission;
mod cleanup;
mod explain;
mod gate_service;
mod usage_service;
mod verbs;

use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use admission::{Admission, HoldStatus, Store};
use async_trait::async_trait;
use cleanup::Cleanup;
use gate_service::{GateService, Machine};
use oxidepm_adapter_guard::approvals::ApprovalLink;
use oxidepm_adapter_guard::config::{Config, ForecastConfig};
use oxidepm_adapter_guard::floors::Evaluator;
use oxidepm_adapter_guard::gate::Gate;
use oxidepm_adapter_guard::ledger::cache::Reach;
use oxidepm_adapter_guard::ledger::forecast::Series;
use oxidepm_adapter_guard::ledger::protect::Protection;
use oxidepm_adapter_guard::ledger::{self, Ledger, Report as LedgerReport};
use oxidepm_adapter_guard::sample::ProcSampler;
use oxidepm_adapter_guard::space::{Reports, SpaceSampler, SYSFS_ROOT};
use oxidepm_adapter_guard::state::State;
use oxidepm_adapter_guard::{Clock, Sampler};
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use oxidepm_time::Timestamp;
use tokio::sync::{mpsc as async_mpsc, watch, Mutex as AsyncMutex, Notify};
use tokio::task::{self, JoinHandle};
use tokio::time::{self, MissedTickBehavior};
use usage_service::{audit_usage, UsageService};

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

struct Monitor {
    sampler: ProcSampler,
    space: Arc<SpaceSampler>,
    evaluator: Evaluator,
    store: Store,
    status: watch::Sender<Arc<Machine>>,
    writer: watch::Receiver<Option<Arc<File>>>,
    scans: async_mpsc::UnboundedReceiver<LaneSample>,
    forecast: ForecastConfig,
    host: Host,
    hold_wake: Arc<Notify>,
}

struct LaneSample {
    lane: String,
    at: i64,
    allocated_bytes: u64,
}

enum Work {
    Sample,
    RecordMounts,
    RecordLane(LaneSample),
}

impl Monitor {
    async fn run(mut self, period: Duration, mut stop: watch::Receiver<bool>) {
        // Keep the directory lock while a blocking sample can still commit state.
        let permit = tokio::select! {
            _ = stop.changed() => return,
            ready = self.writer.wait_for(Option::is_some) => match ready {
                Ok(lock) => lock.clone().expect("writer lock"),
                Err(_) => return,
            },
        };
        let dir = self.store.dir.clone();
        let config = self.forecast;
        let Ok(mut series) = task::spawn_blocking(move || {
            Series::load(&dir, config, Timestamp::now().unix_seconds())
        })
        .await
        else {
            return;
        };
        let mut timer = time::interval(period);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let forecast_period = Duration::from_secs(u64::from(config.interval_seconds));
        let mut forecast_timer =
            time::interval_at(time::Instant::now() + forecast_period, forecast_period);
        forecast_timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            let work = tokio::select! {
                biased;
                _ = stop.changed() => break,
                _ = timer.tick() => Work::Sample,
                _ = forecast_timer.tick() => Work::RecordMounts,
                Some(sample) = self.scans.recv() => Work::RecordLane(sample),
            };
            // Mount queries and state writes may block. Keep the protocol responsive.
            match task::spawn_blocking(move || {
                let notes = match work {
                    Work::Sample => self.sample(&mut series),
                    Work::RecordMounts => {
                        self.record_mounts(&mut series);
                        Vec::new()
                    }
                    Work::RecordLane(sample) => {
                        series.record_lane(&sample.lane, sample.at, sample.allocated_bytes);
                        Vec::new()
                    }
                };
                if let Err(error) =
                    series.save_if_due(&self.store.dir, Timestamp::now().unix_seconds())
                {
                    eprintln!("guard: could not save series.json: {error}");
                }
                (self, series, notes)
            })
            .await
            {
                Ok((monitor, history, notes)) => {
                    self = monitor;
                    series = history;
                    for note in notes {
                        let host = self.host.clone();
                        tokio::spawn(async move {
                            match time::timeout(Duration::from_secs(2), host.audit_note(note)).await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(error)) => {
                                    eprintln!("guard: could not send disk floor note: {error}")
                                }
                                Err(_) => eprintln!("guard: disk floor audit note timed out"),
                            }
                        });
                    }
                }
                Err(error) => {
                    eprintln!("guard: sampling stopped: {error}");
                    return;
                }
            }
        }
        // The ledger has been told to stop. Include its final completed scan before saving.
        while let Some(sample) = self.scans.recv().await {
            series.record_lane(&sample.lane, sample.at, sample.allocated_bytes);
        }
        let _ = task::spawn_blocking(move || {
            let _permit = permit;
            if let Err(error) = series.flush(&self.store.dir, Timestamp::now().unix_seconds()) {
                eprintln!("guard: could not save series.json: {error}");
            }
        })
        .await;
    }

    fn sample(&mut self, series: &mut Series) -> Vec<String> {
        let space = self.space.read(Path::new(SYSFS_ROOT));
        let mut readings = self.sampler.sample().ok();
        if let Some(sample) = &mut readings {
            for (name, report) in &space {
                report.record_metrics(name, sample);
            }
        }
        let crossings = self
            .evaluator
            .refresh_readings(&SystemClock, readings.as_ref());
        match self.store.refresh_usage() {
            Ok(true) => self.hold_wake.notify_one(),
            Ok(false) => {}
            Err(error) => eprintln!("guard: {error}"),
        }
        let now = Timestamp::now();
        if self.status.borrow().sampled_at.is_none() {
            for (mount, free_bytes) in self.evaluator.fresh_disk_readings() {
                series.record_mount(mount, now.unix_seconds(), free_bytes);
            }
        }
        let saved = self.store.state.lock().unwrap().save_sample(
            &self.store.dir,
            self.evaluator.snapshot(),
            crossings,
            now,
        );
        self.publish(
            series,
            now.unix_seconds(),
            Some(Instant::now()),
            self.evaluator.fresh_disk_readings(),
            space,
        );
        saved.unwrap_or_else(|error| {
            eprintln!("guard: could not save state.json: {error}");
            Vec::new()
        })
    }

    fn record_mounts(&self, series: &mut Series) {
        let readings: Vec<_> = self.sampler.disk_readings().collect();
        let now = Timestamp::now().unix_seconds();
        for &(mount, free_bytes) in &readings {
            series.record_mount(mount, now, free_bytes);
        }
        let machine = self.status.borrow();
        let sampled_at = machine.sampled_at;
        let space = machine.status.space.clone();
        drop(machine);
        self.publish(series, now, sampled_at, readings, space);
    }

    fn publish<'a>(
        &self,
        series: &Series,
        now: i64,
        sampled_at: Option<Instant>,
        readings: impl IntoIterator<Item = (&'a str, u64)>,
        space: Reports,
    ) {
        let mut status = self.evaluator.status();
        status.space = space;
        for (mount, free_bytes) in readings {
            if let Some(floors) = self.evaluator.disk_floors(mount) {
                let forecast = series.forecast(
                    mount,
                    now,
                    free_bytes,
                    floors,
                    self.evaluator.lanes_on_mount(mount),
                );
                status.forecast.insert(mount.to_owned(), forecast);
            }
        }
        self.status
            .send_replace(Arc::new(Machine { status, sampled_at }));
    }
}

struct Guard {
    space: Arc<SpaceSampler>,
    gate: Arc<GateService>,
    gate_timer: JoinHandle<()>,
    approval: ApprovalLink,
    host: Host,
    tags: Arc<BTreeMap<String, Vec<String>>>,
    cleanup: Cleanup,
    override_commands: AsyncMutex<()>,
    store: Store,
    writer: watch::Receiver<Option<Arc<File>>>,
    status: watch::Receiver<Arc<Machine>>,
    holds: watch::Receiver<HoldStatus>,
    wake: Arc<Notify>,
    monitor: Mutex<Option<JoinHandle<()>>>,
    monitor_stop: watch::Sender<bool>,
    admission: JoinHandle<()>,
    usage_audit: JoinHandle<()>,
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
        self.cleanup.stop();
        self.ledger_stop.lock().unwrap().take();
        self.gate_timer.abort();
        self.admission.abort();
        self.usage_audit.abort();
        self.monitor_stop.send_replace(true);
        let monitor = self.monitor.lock().unwrap().take();
        if let Some(monitor) = monitor {
            let _ = monitor.await;
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let exit = run_with_host("guard", env!("CARGO_PKG_VERSION"), |init, host| {
        let state_dir = Path::new(&init.paths.state);
        let mut config = Config::load(state_dir).unwrap_or_else(|error| refuse(error));
        let state = State::read(state_dir)
            .unwrap_or_else(|error| refuse(format_args!("state.json: {error}")));
        let ledger_config = &config.ledger;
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
            ledger_config,
            protection.clone(),
            Instant::now(),
        );
        let (ledger_report, ledger_status) = watch::channel(ledger.report());
        let (ledger_stop, ledger_stopped) = mpsc::channel();
        let ledger_period = Duration::from_secs(u64::from(ledger_config.tick_seconds));
        let evaluator = Evaluator::new(&config, state.snapshot(), &SystemClock)
            .unwrap_or_else(|error| refuse(error));
        let (notes, usage_notes) = async_mpsc::unbounded_channel();
        let usage = UsageService::new(std::mem::take(&mut config.usage), state_dir, notes)
            .unwrap_or_else(|error| refuse(error));
        let usage_audit = tokio::spawn(audit_usage(host.clone(), usage_notes));
        let store = Store {
            dir: state_dir.to_owned(),
            state: Arc::new(Mutex::new(state)),
            usage: Arc::new(usage),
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
            ledger_status.clone(),
            config.sample_interval_seconds,
            config.gate.job_log_bytes,
        ));
        let (write_permit, writer) = watch::channel(None);
        let (scan_sender, scans) = async_mpsc::unbounded_channel();
        let (monitor_stop, stop) = watch::channel(false);
        let space = Arc::new(SpaceSampler::new(&config));
        let wake = Arc::new(Notify::new());
        let monitor = Monitor {
            space: space.clone(),
            sampler: ProcSampler::new(std::mem::take(&mut config.mounts)),
            evaluator,
            store: store.clone(),
            status: sender,
            writer: writer.clone(),
            scans,
            forecast: config.forecast,
            host: host.clone(),
            hold_wake: wake.clone(),
        };
        let period = Duration::from_secs(u64::from(config.sample_interval_seconds));
        let hold_period = Duration::from_millis(u64::from(config.hold_sync_interval_ms));
        let (hold_status, holds) = watch::channel(HoldStatus::default());
        let tags = Arc::new(std::mem::take(&mut config.tags));
        let admission = Admission {
            host: host.clone(),
            store: store.clone(),
            tags: tags.clone(),
            wake: wake.clone(),
            status: hold_status,
        };
        let ledger_writer = writer.clone();
        let ledger_enabled = !ledger_roots.is_empty();
        tokio::spawn(async move {
            let mut writer = ledger_writer;
            if !ledger_enabled {
                return;
            }
            let permit = match writer.wait_for(Option::is_some).await {
                Ok(lock) => lock.clone().expect("writer lock"),
                Err(_) => return,
            };
            // One dedicated thread, so lowering its priority leaves other work alone.
            let spawned = std::thread::Builder::new()
                .name("guard-ledger".into())
                .spawn(move || {
                    let _permit = permit;
                    ledger::run(ledger, ledger_period, ledger_stopped, |report, finished| {
                        if let Some(lane) = finished {
                            let item = &report.lanes[lane];
                            if !item.orphan {
                                if let Some(figure) =
                                    item.figure.as_ref().filter(|fig| fig.reach == Reach::Ok)
                                {
                                    let _ = scan_sender.send(LaneSample {
                                        lane: lane.to_owned(),
                                        at: figure.scanned_at.unix_seconds(),
                                        allocated_bytes: figure.allocated_bytes,
                                    });
                                }
                            }
                        }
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
            space,
            gate: gate.clone(),
            gate_timer,
            approval: ApprovalLink::new(host.clone()),
            host,
            tags,
            cleanup: Cleanup::default(),
            override_commands: AsyncMutex::new(()),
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
            monitor: Mutex::new(Some(tokio::spawn(monitor.run(period, stop)))),
            monitor_stop,
            usage_audit,
            admission: tokio::spawn(async move {
                match admission.acquire_state().await {
                    Ok(Some(lock)) => {
                        // The previous service may have committed tickets or yields while we waited.
                        if let Err(error) = gate.reload(&config) {
                            eprintln!("guard: could not load gate.json: {error}");
                            return;
                        }
                        if let Err(error) = admission.store.usage.reload(&admission.store.dir) {
                            eprintln!("guard: {error}");
                            return;
                        }
                        if let Err(error) = admission.store.refresh_usage() {
                            eprintln!("guard: {error}");
                        }
                        write_permit.send_replace(Some(Arc::new(lock)));
                        admission.run(hold_period, gate).await;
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
    // SAFETY: Exit the adapter with a failure status after reporting the refusal.
    unsafe { libc::_exit(1) }
}
