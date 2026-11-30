//! A single worker orders lifecycle events, snapshots and operator feedback.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InitializeParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{Host, Output, Service};
use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::delta::Subject;
use oxidepm_adapter_sentinel::probes::Linux;
use oxidepm_adapter_sentinel::rules::logpat::{Action, LogMatch, LogRules};
use oxidepm_adapter_sentinel::rules::{self, heartbeat, AppPoll};
use oxidepm_adapter_sentinel::store::Store;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, MissedTickBehavior};

use crate::verbs::{Command, Reply, Source};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const LOG_QUEUE: usize = 64;
const MAX_LOG_ACTIONS: usize = 8;

pub struct Sentinel {
    input: mpsc::Sender<Input>,
    logs: mpsc::Sender<EventParams>,
    task: Mutex<Option<JoinHandle<()>>>,
    stopped: Arc<Mutex<String>>,
}

enum Input {
    Lifecycle(Box<EventParams>, u64),
    Invoke {
        command: Command,
        dry_run: bool,
        reply: oneshot::Sender<Reply>,
    },
}

impl Sentinel {
    pub fn new(init: &InitializeParams, host: Host) -> Self {
        let path = PathBuf::from(&init.paths.state);
        let capacity = usize::try_from(init.limits.event_queue)
            .unwrap_or(1024)
            .clamp(1, 1024);
        let (input, rx) = mpsc::channel(capacity);
        let (logs, log_rx) = mpsc::channel(LOG_QUEUE);
        let stopped = Arc::new(Mutex::new("Sentinel is stopping".into()));
        let error = Arc::clone(&stopped);
        let task = tokio::spawn(async move {
            if let Err(problem) = run(&path, host, rx, log_rx).await {
                let message = format!("Sentinel could not use its state: {problem}");
                eprintln!("{message}");
                *error.lock().expect("Sentinel error lock") = message;
            }
        });
        Self {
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
        }
    }

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let command = match Command::parse(call.argv) {
            Ok(command) => command,
            Err(reply) => return reply.send(out),
        };
        let (reply, receive) = oneshot::channel();
        let submitted = self
            .input
            .send(Input::Invoke {
                command,
                dry_run: call.dry_run,
                reply,
            })
            .await;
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

async fn run(
    path: &Path,
    host: Host,
    mut input: mpsc::Receiver<Input>,
    mut logs: mpsc::Receiver<EventParams>,
) -> io::Result<()> {
    let config = Config::load(path)?;
    let mut log_rules = LogRules::new(&config)?;
    let mut log_actions = JoinSet::<(u32, LogMatch, String)>::new();
    let mut hold_pending = BTreeSet::new();
    let mut store = Store::open(path)?;
    let policy = config.policy();
    let mut source = Source::Waiting;
    let mut tick = tokio::time::interval(Duration::from_secs(u64::from(config.poll_interval_secs)));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tick.reset();
    let mut request = Some(Box::pin(status(host.clone())));
    let mut changed_during_poll = BTreeSet::new();
    let mut last_poll = Instant::now();
    let mut heartbeat_raised = false;
    let heartbeat_threshold = heartbeat::threshold(&config);
    loop {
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
                    Some(Input::Invoke { command, dry_run, reply }) => {
                        let view = command.run(
                            &mut store, source, config.poll_interval_secs, now_ms(), policy, dry_run,
                        )?;
                        let _ = reply.send(view);
                    }
                    None => return Ok(()),
                }
            }
            result = async { request.as_mut().expect("pending poll").await }, if request.is_some() => {
                request = None;
                let now = now_ms();
                let complete = result.as_ref().is_some_and(AppPoll::complete);
                source = if complete { Source::Ready } else { Source::Unavailable };
                if complete {
                    last_poll = Instant::now();
                    heartbeat_raised = false;
                }
                store.update_with_options(now, policy, |engine, options| {
                    if let Some(snapshot) = result {
                        snapshot.apply(engine, options, &config.rules, &changed_during_poll, now, policy);
                    }
                    rules::host::observe(&Linux, &config.rules, engine, now, policy);
                    if complete || heartbeat_threshold.is_none() || heartbeat_raised {
                        heartbeat::observation(&config, last_poll.elapsed(), now).apply(engine, now, policy);
                    }
                })?;
            }
            _ = tick.tick(), if request.is_none() => {
                changed_during_poll.clear();
                request = Some(Box::pin(status(host.clone())));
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
                let (app, hit, detail) = done.map_err(io::Error::other)?;
                hold_pending.remove(&app);
                let now = now_ms();
                store.update(now, policy, |engine| hit.observe(engine, now, policy, Some(detail)))?;
            }
            Some(event) = logs.recv() => {
                let now = now_ms();
                let hits = log_rules.batch(event, now);
                store.write_log_evidence(hits.iter().flat_map(|hit| &hit.evidence))?;
                for mut hit in hits {
                    let Subject::App(app) = hit.key.subject else { continue };
                    if request.is_some() {
                        changed_during_poll.insert(app);
                    }
                    let start = hit.action == Action::Hold && hold_pending.len() < MAX_LOG_ACTIONS
                        && hold_pending.insert(app);
                    let detail = match hit.action {
                        Action::Hold if start => {
                            hit.expires_at = hit.expires_at.max(now + 6_000);
                            Some("Requesting app hold".into())
                        }
                        Action::Hold => Some("App hold request could not be queued".into()),
                        _ => None,
                    };
                    store.update(now, policy, |engine| hit.observe(engine, now, policy, detail))?;
                    if start {
                        log_actions.spawn(crate::log_action::hold(host.clone(), hit));
                    }
                }
            }
        }
    }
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
