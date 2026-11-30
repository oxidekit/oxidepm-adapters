//! A single worker orders lifecycle events, snapshots and operator feedback.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InitializeParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{Host, Output, Service};
use oxidepm_adapter_sentinel::store::Store;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::config::Config;
use crate::rules::{self, Observation};
use crate::verbs::{Command, Reply, Source};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Sentinel {
    input: mpsc::Sender<Input>,
    task: Mutex<Option<JoinHandle<()>>>,
    stopped: Arc<Mutex<String>>,
}

enum Input {
    Observation(Observation, u64),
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
        let stopped = Arc::new(Mutex::new("Sentinel is stopping".into()));
        let error = Arc::clone(&stopped);
        let task = tokio::spawn(async move {
            if let Err(problem) = run(&path, host, rx).await {
                let message = format!("Sentinel could not use its state: {problem}");
                eprintln!("{message}");
                *error.lock().expect("Sentinel error lock") = message;
            }
        });
        Self {
            input,
            task: Mutex::new(Some(task)),
            stopped,
        }
    }
}

#[async_trait]
impl Service for Sentinel {
    async fn event(self: Arc<Self>, event: EventParams) {
        let now = now_ms();
        if let Some(observation) = rules::lifecycle(event, now) {
            // The next status snapshot reconciles observations dropped during a burst.
            let _ = self.input.try_send(Input::Observation(observation, now));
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

async fn run(path: &Path, host: Host, mut input: mpsc::Receiver<Input>) -> io::Result<()> {
    let config = Config::load(path)?;
    let mut store = Store::open(path)?;
    let policy = config.policy();
    let mut source = Source::Waiting;
    let mut tick = tokio::time::interval(Duration::from_secs(u64::from(config.poll_interval_secs)));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tick.reset();
    let mut request = Some(Box::pin(status(host.clone())));
    let mut changed_during_poll = BTreeSet::new();
    loop {
        let deadline = store.engine().deadline(policy);
        tokio::select! {
            biased;
            message = input.recv() => {
                match message {
                    Some(Input::Observation(observation, at)) => {
                        if request.is_some() {
                            changed_during_poll.insert(observation.key.clone());
                        }
                        store.update(at, policy, |engine| {
                            engine.observe(observation.key, observation.sample, at, policy);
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
                if let Some(snapshot) = result.and_then(|r| rules::snapshot(r, now)) {
                    source = Source::Ready;
                    store.update(now, policy, |engine| {
                        let missing: Vec<_> = engine.items()
                            .map(|(item, _)| &item.key)
                            .filter(|key| !snapshot.contains_key(key) && !changed_during_poll.contains(key))
                            .cloned()
                            .collect();
                        for key in missing {
                            engine.observe(key, None, now, policy);
                        }
                        for (key, sample) in snapshot {
                            if !changed_during_poll.contains(&key) {
                                engine.observe(key, Some(sample), now, policy);
                            }
                        }
                    })?;
                } else {
                    source = Source::Unavailable;
                }
            }
            _ = tick.tick(), if request.is_none() => {
                changed_during_poll.clear();
                request = Some(Box::pin(status(host.clone())));
            }
            _ = async {
                let remaining = deadline.expect("pending alert").saturating_sub(now_ms());
                tokio::time::sleep(Duration::from_millis(remaining)).await;
            }, if deadline.is_some() && !matches!(source, Source::Waiting) => {
                store.update(now_ms(), policy, |_| ())?;
            }
        }
    }
}

async fn status(host: Host) -> Option<Value> {
    tokio::time::timeout(REQUEST_TIMEOUT, host.request(json!({"type": "status"})))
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
