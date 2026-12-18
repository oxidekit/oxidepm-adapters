//! A single worker orders lifecycle events, snapshots and operator feedback.

use std::collections::{BTreeSet, VecDeque};
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InitializeParams, InvokeParams, InvokeResult};
use oxidepm_adapter_proto::permissions::HostLevel;
use oxidepm_adapter_sdk::{Host, Output, Service};
use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::hook::UnlockHook;
use oxidepm_adapter_sentinel::probes::Linux;
use oxidepm_adapter_sentinel::rules::logpat::{Action, LogBatch, LogMatch, LogRules};
use oxidepm_adapter_sentinel::rules::{self, heartbeat, keyring, AppPoll};
use oxidepm_adapter_sentinel::store::Store;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, MissedTickBehavior};

use oxidepm_adapter_sentinel::verbs::{Command, PollStatus, Reply, Source};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const LOG_QUEUE: usize = 64;
const MAX_LOG_ACTIONS: usize = 8;
const LOG_ACTION_QUEUE: usize = 64;

pub struct Sentinel {
    path: PathBuf,
    input: mpsc::Sender<Input>,
    logs: mpsc::Sender<EventParams>,
    task: Mutex<Option<JoinHandle<()>>>,
    stopped: Arc<Mutex<String>>,
}

enum Input {
    Lifecycle(Box<EventParams>, u64),
    Approval(Box<EventParams>),
    Invoke {
        command: Command,
        reply: oneshot::Sender<Reply>,
    },
}

impl Sentinel {
    pub fn new(init: &InitializeParams, host: Host) -> Self {
        let path = PathBuf::from(&init.paths.state);
        let worker_path = path.clone();
        let capacity = usize::try_from(init.limits.event_queue)
            .unwrap_or(1024)
            .clamp(1, 1024);
        let (input, rx) = mpsc::channel(capacity);
        let (logs, log_rx) = mpsc::channel(LOG_QUEUE);
        let stopped = Arc::new(Mutex::new("Sentinel is stopping".into()));
        let error = Arc::clone(&stopped);
        let lifecycle_granted = init.grant.level >= HostLevel::Lifecycle;
        let task = tokio::spawn(async move {
            if let Err(problem) = run(&worker_path, host, lifecycle_granted, rx, log_rx).await {
                let message = format!("Sentinel could not use its state: {problem}");
                eprintln!("{message}");
                *error.lock().expect("Sentinel error lock") = message;
            }
        });
        Self {
            path,
            input,
            logs,
            task: Mutex::new(Some(task)),
            stopped,
        }
    }
}

#[async_trait]
impl Service for Sentinel {
    async fn event(self: Arc<Self>, event: EventParams) {
        if event.family == "log" {
            let _ = self.logs.try_send(event);
        } else if event.family == "lifecycle" && event.app.is_some() {
            // Preserve per-app options carried by lifecycle events.
            let _ = self
                .input
                .send(Input::Lifecycle(Box::new(event), now_ms()))
                .await;
        } else if event.family == "approval" {
            let _ = self.input.send(Input::Approval(Box::new(event))).await;
        }
    }

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let command = match Command::parse(call.argv) {
            Ok(command) => command,
            Err(reply) => return reply.send(out),
        };
        if command.requires_human() && call.actor.class != "human" {
            return Reply::error(1, "only a human actor may run this sentinel command").send(out);
        }
        if call.dry_run {
            let preview = (|| {
                let config = Config::load(&self.path)?;
                let mut store = Store::preview(&self.path)?;
                command.run(
                    &mut store,
                    PollStatus {
                        source: Source::Waiting,
                        interval: config.poll_interval_secs,
                        keyring: None,
                    },
                    now_ms(),
                    config.policy(),
                    true,
                )
            })();
            return match preview {
                Ok(reply) => reply,
                Err(problem) => {
                    Reply::error(1, &format!("Sentinel could not use its state: {problem}"))
                }
            }
            .send(out);
        }
        let (reply, receive) = oneshot::channel();
        let submitted = self.input.send(Input::Invoke { command, reply }).await;
        if submitted.is_ok() {
            if let Ok(reply) = receive.await {
                return reply.send(out);
            }
        }
        Reply::error(1, &self.stopped.lock().expect("Sentinel error lock")).send(out)
    }

    async fn shutdown(self: Arc<Self>) {
        let task = self.task.lock().expect("Sentinel task lock").take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

async fn lock_state(path: &Path, host: &Host, lifecycle_granted: bool) -> io::Result<Option<File>> {
    let dir = File::open(path)?;
    loop {
        match dir.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
        if lifecycle_granted {
            return Ok(Some(dir));
        }
        // A rehearsal has a read host level and no admission. Clearing a hold on all apps
        // is always invalid, so the reply can distinguish a read-level service from a
        // rehearsal without affecting any app.
        let reply = tokio::time::timeout(
            REQUEST_TIMEOUT,
            host.request(json!({"type": "clear_hold", "app": {"by": "all"}})),
        )
        .await
        .ok()
        .and_then(Result::ok);
        let retry = match reply {
            Some(ref reply) if reply["code"] == "E_INVALID_SELECTOR" => return Ok(Some(dir)),
            Some(ref reply) if reply["code"] == "E_POLICY_DENIED" => return Ok(None),
            Some(ref reply) if reply["code"] == "E_RATE_LIMITED" => Duration::from_secs(12),
            None => Duration::from_millis(500),
            Some(reply) => {
                return Err(io::Error::other(format!(
                    "unexpected admission check response: {reply}"
                )));
            }
        };
        dir.unlock()?;
        tokio::time::sleep(retry).await;
    }
}

async fn run(
    path: &Path,
    host: Host,
    lifecycle_granted: bool,
    mut input: mpsc::Receiver<Input>,
    mut logs: mpsc::Receiver<EventParams>,
) -> io::Result<()> {
    let Some(_state_lock) = lock_state(path, &host, lifecycle_granted).await? else {
        return Ok(());
    };
    let config = Config::load(path)?;
    let mut log_rules = LogRules::new(&config)?;
    let mut log_actions = JoinSet::<(LogMatch, String)>::new();
    let mut hold_pending = BTreeSet::new();
    let mut queued_actions = VecDeque::<LogMatch>::new();
    let mut store = Store::open_with_outputs(path, config.outputs, now_ms())?;
    let policy = config.policy();
    let mut source = Source::Waiting;
    let mut tick = tokio::time::interval(Duration::from_secs(u64::from(config.poll_interval_secs)));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tick.reset();
    let mut keyring_history = keyring::History::default();
    let mut keyring_reading: Option<keyring::Reading> = None;
    let keyring_enabled = config.rules.keyring.enabled;
    let mut hook = config
        .rules
        .keyring
        .unlock_hook
        .as_ref()
        .map(UnlockHook::new);
    let bus_path = keyring_enabled
        .then(|| std::env::var_os(keyring::BUS_ENV).map(PathBuf::from))
        .flatten();
    let keyring_interval = Duration::from_secs(u64::from(config.rules.keyring.interval_secs));
    let mut keyring_polled_at = Instant::now();
    let mut request = Some(Box::pin(poll(
        host.clone(),
        keyring_enabled,
        bus_path.as_deref(),
    )));
    let mut changed_during_poll = BTreeSet::new();
    let mut last_poll = Instant::now();
    let mut heartbeat_raised = false;
    let heartbeat_threshold = heartbeat::threshold(&config);
    loop {
        while log_actions.len() < MAX_LOG_ACTIONS {
            let Some(index) = queued_actions
                .iter()
                .position(|hit| !hold_pending.contains(&hit.app_id()))
            else {
                break;
            };
            let hit = queued_actions.remove(index).expect("queued hold action");
            if hit.expires_at > now_ms() {
                hold_pending.insert(hit.app_id());
                log_actions.spawn(crate::breaker::apply(host.clone(), hit));
            }
        }
        let deadline = store.engine().deadline(policy);
        let heartbeat_deadline = heartbeat_threshold
            .filter(|_| !heartbeat_raised)
            .map(|age| last_poll + age);
        tokio::select! {
            biased;
            message = input.recv() => {
                match message {
                    Some(Input::Lifecycle(event, at)) => {
                        if let Some(app) = event.app.as_ref().filter(|_| request.is_some()) {
                            changed_during_poll.insert(app.id);
                        }
                        store.update_with_options(at, policy, |engine, options| {
                            rules::remember(&event, options);
                            if let Some(observation) = rules::lifecycle::event(&event, &config.rules, at) {
                                observation.apply(engine, at, policy);
                            }
                        })?;
                    }
                    Some(Input::Approval(event)) => {
                        if let Some(hook) = &mut hook {
                            if let Some(detail) = hook.event(&event, &host, path).await {
                                let now = now_ms();
                                store.update(now, policy, |engine| {
                                    keyring::update_hook_detail(engine, now, policy, detail.clone());
                                })?;
                                if let Some(reading) = keyring_reading.as_mut().filter(|reading| reading.state == keyring::State::Locked) {
                                    reading.detail = Some(detail);
                                }
                            }
                        }
                    }
                    Some(Input::Invoke { command, reply }) => {
                        let view = command.run(
                            &mut store,
                            PollStatus {
                                source,
                                interval: config.poll_interval_secs,
                                keyring: keyring_reading.as_ref(),
                            },
                            now_ms(),
                            policy,
                            false,
                        )?;
                        let _ = reply.send(view);
                    }
                    None => return Ok(()),
                }
            }
            (snapshot, keyring_state) = async { request.as_mut().expect("pending poll").await }, if request.is_some() => {
                request = None;
                let now = now_ms();
                let complete = snapshot.as_ref().is_some_and(AppPoll::complete);
                source = if complete { Source::Ready } else { Source::Unavailable };
                if complete {
                    last_poll = Instant::now();
                    heartbeat_raised = false;
                }
                let mut reading = keyring_state.map(|state| keyring_history.record(state, now));
                if let (Some(hook), Some(reading)) = (&mut hook, &mut reading) {
                    let detail = hook.observe(reading.state, &mut store, &host, now).await?;
                    if reading.state == keyring::State::Locked {
                        reading.detail = detail.or_else(|| keyring::hook_detail(store.engine(), now));
                    }
                }
                store.update_with_options(now, policy, |engine, options| {
                    if let Some(snapshot) = snapshot {
                        snapshot.apply(engine, options, &config.rules, &changed_during_poll, now, policy);
                    }
                    rules::host::observe(&Linux, &config.rules, engine, now, policy);
                    if let Some(observation) = reading.as_ref().and_then(keyring::Reading::observation) {
                        observation.apply(engine, now, policy);
                    }
                    if !keyring_enabled {
                        keyring::clear().apply(engine, now, policy);
                    }
                    if complete || heartbeat_threshold.is_none() || heartbeat_raised {
                        heartbeat::observation(&config, last_poll.elapsed(), now).apply(engine, now, policy);
                    }
                })?;
                if reading.is_some() {
                    keyring_reading = reading;
                }
            }
            _ = tick.tick(), if request.is_none() => {
                changed_during_poll.clear();
                let due = keyring_enabled && keyring_polled_at.elapsed() >= keyring_interval;
                if due {
                    keyring_polled_at = Instant::now();
                }
                request = Some(Box::pin(poll(host.clone(), due, bus_path.as_deref())));
            }
            _ = async {
                tokio::time::sleep_until(heartbeat_deadline.expect("heartbeat deadline")).await;
            }, if heartbeat_deadline.is_some() => {
                let now = now_ms();
                store.update(now, policy, |engine| {
                    heartbeat::observation(&config, last_poll.elapsed(), now).apply(engine, now, policy);
                })?;
                heartbeat_raised = true;
            }
            _ = async {
                let remaining = deadline.expect("pending alert").saturating_sub(now_ms());
                tokio::time::sleep(Duration::from_millis(remaining)).await;
            }, if deadline.is_some() && !matches!(source, Source::Waiting) => {
                store.update(now_ms(), policy, |_| ())?;
            }
            Some(done) = log_actions.join_next(), if !log_actions.is_empty() => {
                let (hit, detail) = done.map_err(io::Error::other)?;
                hold_pending.remove(&hit.app_id());
                let now = now_ms();
                store.update(now, policy, |engine| {
                    let current = engine.items().find(|(item, _)| item.key == hit.key);
                    let first = hit.evidence.first().map(|line| &line.id);
                    if current.is_none_or(|(item, _)| item.sample.evidence_ids.first() == first) {
                        hit.observe(engine, now, policy, Some(detail));
                    }
                })?;
            }
            Some(event) = logs.recv() => {
                let now = now_ms();
                let Some(batch) = LogBatch::parse(event) else {
                    continue;
                };
                let canaries = batch.find_canaries(store.canaries());
                let hits = log_rules.match_batch(&batch, now, |seq| canaries.contains_line(seq));
                store.write_log_evidence(
                    canaries.evidence().chain(hits.iter().flat_map(|hit| &hit.evidence))
                )?;
                if !canaries.is_empty() && request.is_some() {
                    changed_during_poll.insert(batch.app_id());
                }
                store.observe_canaries(&canaries, now, policy)?;
                for hit in hits {
                    if request.is_some() {
                        changed_during_poll.insert(hit.app_id());
                    }
                    let (enqueue, detail) = match hit.action {
                        Action::Breaker if !lifecycle_granted => (false, Some("Login circuit breaker requires the lifecycle host grant")),
                        Action::Hold | Action::Breaker if queued_actions.len() < LOG_ACTION_QUEUE =>
                            (true, Some("Requesting app hold")),
                        Action::Hold | Action::Breaker => (false, Some("App hold request could not be queued")),
                        Action::Flag | Action::Notify => (false, None),
                    };
                    store.update(now, policy, |engine| hit.observe(engine, now, policy, detail.map(str::to_owned)))?;
                    if enqueue {
                        queued_actions.push_back(hit);
                    }
                }
            }
        }
    }
}

async fn poll(
    host: Host,
    probe_keyring: bool,
    bus_path: Option<&Path>,
) -> (Option<AppPoll>, Option<keyring::State>) {
    tokio::join!(status(host), async {
        if probe_keyring {
            Some(keyring::probe(bus_path).await)
        } else {
            None
        }
    })
}

async fn status(host: Host) -> Option<AppPoll> {
    let (specs, operational) =
        tokio::join!(request(&host, "status"), request(&host, "status_snapshot"),);
    AppPoll::new(specs?, operational)
}

async fn request(host: &Host, kind: &str) -> Option<Value> {
    tokio::time::timeout(REQUEST_TIMEOUT, host.request(json!({"type": kind})))
        .await
        .ok()?
        .ok()
}

fn now_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    millis.try_into().unwrap_or(u64::MAX)
}
