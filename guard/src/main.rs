mod admission;

use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use admission::{Admission, HoldStatus, Store};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::floors::{Evaluator, Status};
use oxidepm_adapter_guard::holds::HoldRule;
use oxidepm_adapter_guard::sample::ProcSampler;
use oxidepm_adapter_guard::state::State;
use oxidepm_adapter_guard::Clock;
use oxidepm_adapter_proto::messages::{ActorView, EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{run_with_host, Exit, Output, Service};
use serde_json::{json, Value};
use tokio::sync::{watch, Notify};
use tokio::task::{self, JoinHandle};
use tokio::time::{self, MissedTickBehavior};

const HOLD_USAGE: &str =
    "Usage: oxidepm guard hold add TAG --reason REASON --until RFC3339 | list | lift TAG";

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
    store: Store,
    writer: watch::Receiver<Option<Arc<File>>>,
    status: watch::Receiver<Status>,
    holds: watch::Receiver<HoldStatus>,
    wake: Arc<Notify>,
    monitor: JoinHandle<()>,
    admission: JoinHandle<()>,
}

impl Guard {
    fn active_holds(&self) -> Vec<HoldRule> {
        self.store
            .state
            .lock()
            .unwrap()
            .active_holds(Utc::now())
            .cloned()
            .collect()
    }

    async fn hold_command(
        &self,
        args: &[&str],
        actor: ActorView,
        dry_run: bool,
    ) -> Result<(String, Value), String> {
        if args == ["list"] {
            let holds = self.active_holds();
            let text = if holds.is_empty() {
                "No active hold rules.\n".into()
            } else {
                holds.iter().map(rule_line).collect()
            };
            return Ok((text, json!({"active_holds": holds})));
        }
        if actor.class != "human" {
            return Err("only a person may add or lift Guard hold rules".into());
        }
        let now = Utc::now();
        match args {
            ["add", tag, "--reason", reason, "--until", expires]
            | ["add", tag, "--until", expires, "--reason", reason] => {
                let expires_at = DateTime::parse_from_rfc3339(expires)
                    .map_err(|_| "hold expiry must be an RFC 3339 timestamp".to_string())?
                    .to_utc();
                let rule = HoldRule {
                    tag: (*tag).into(),
                    reason: (*reason).into(),
                    owner: actor,
                    expires_at,
                };
                rule.validate(now).map_err(|error| error.to_string())?;
                let rule = HoldRule {
                    reason: reason.trim().to_owned(),
                    ..rule
                };
                if !dry_run {
                    self.wait_for_writer().await?;
                    self.store
                        .state
                        .lock()
                        .unwrap()
                        .add_hold(&self.store.dir, rule.clone(), Utc::now())
                        .map_err(|error| error.to_string())?;
                    self.wake.notify_one();
                }
                let verb = if dry_run { "Would add" } else { "Added" };
                Ok((
                    format!("{verb} {}", rule_line(&rule)),
                    json!({"hold": rule, "dry_run": dry_run}),
                ))
            }
            ["lift", tag] => {
                let lifted = if dry_run {
                    self.active_holds()
                        .iter()
                        .filter(|rule| rule.tag == *tag)
                        .count()
                } else {
                    self.wait_for_writer().await?;
                    let lifted = self
                        .store
                        .state
                        .lock()
                        .unwrap()
                        .lift_holds(&self.store.dir, tag, Utc::now())
                        .map_err(|error| error.to_string())?;
                    self.wake.notify_one();
                    lifted
                };
                if lifted == 0 {
                    return Err("no active hold rule matches that tag".into());
                }
                let verb = if dry_run { "Would lift" } else { "Lifted" };
                Ok((
                    format!("{verb} {lifted} hold rule(s) for {tag}.\n"),
                    json!({"tag": tag, "lifted": lifted, "dry_run": dry_run}),
                ))
            }
            _ => Err(HOLD_USAGE.into()),
        }
    }

    async fn wait_for_writer(&self) -> Result<(), String> {
        let mut writer = self.writer.clone();
        time::timeout(Duration::from_secs(2), async {
            writer.wait_for(Option::is_some).await.map(drop)
        })
        .await
        .map_err(|_| "Guard is still starting. Try again shortly.")?
        .map_err(|_| "Guard could not open its state for writing".into())
    }
}

fn rule_line(rule: &HoldRule) -> String {
    format!(
        "hold for tag {} until {} by {}:{}: {}\n",
        rule.tag,
        rule.expires_at.to_rfc3339(),
        rule.owner.class,
        rule.owner.label,
        rule.reason
    )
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
                status["active_holds"] = json!(self.active_holds());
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
                text.extend(self.active_holds().iter().map(rule_line));
                let holds = self.holds.borrow();
                for hold in holds.app_holds.values() {
                    text.push_str(&format!("app {} held for tag {} until {}: {}\n", hold.name, hold.tag, hold.expires_at.to_rfc3339(), hold.reason));
                }
                for issue in holds.hold_issues.values() {
                    text.push_str(&format!("app {}: {}\n", issue.name, issue.message));
                }
                if let Some(error) = &holds.hold_sync_error {
                    text.push_str(&format!("hold sync: {error}\n"));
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
            ("guard", ["hold", args @ ..]) => {
                match self.hold_command(args, call.actor, call.dry_run).await {
                    Ok((text, result)) => {
                        out.stdout(text);
                        return InvokeResult { exit_code: 0, result: Some(result) };
                    }
                    Err(error) => error,
                }
            }
            ("guard", [command @ ("ledger" | "space" | "yield"), ..]) => {
                format!("guard {command} is not available yet")
            }
            _ => "Usage: oxidepm guard status [--json] | explain | gate [--json] | hold add|list|lift".to_string(),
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
        let state = State::read(state_dir)
            .unwrap_or_else(|error| refuse(format_args!("state.json: {error}")));
        let evaluator = Evaluator::new(&config, state.snapshot(), &SystemClock)
            .unwrap_or_else(|error| refuse(error));
        let store = Store {
            dir: state_dir.to_owned(),
            state: Arc::new(Mutex::new(state)),
        };
        let (sender, status) = watch::channel(evaluator.status());
        let (write_permit, writer) = watch::channel(None);
        let monitor = Monitor {
            sampler: ProcSampler::new(config.mounts),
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
            tags: config.tags,
            wake: wake.clone(),
            status: hold_status,
        };
        Guard {
            store,
            writer,
            status,
            holds,
            wake,
            monitor: tokio::spawn(monitor.run(period)),
            admission: tokio::spawn(async move {
                match admission.acquire_state().await {
                    Ok(Some(lock)) => {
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
