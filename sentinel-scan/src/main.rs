//! A service that monitors local Git metadata for configured repositories.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{EventParams, InitializeParams, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::{Exit, Output, Service};
use oxidepm_adapter_sentinel::store::Store;
use oxidepm_adapter_sentinel::verbs::{Command, PollStatus, Reply, Source};
use oxidepm_adapter_sentinel_scan::config::Config;
use oxidepm_adapter_sentinel_scan::confine::{Confined, Opener};
use oxidepm_adapter_sentinel_scan::repo::{ScanReport, Scanner};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

mod worker;

use worker::{ScanError, Snapshot, Worker};

const PUBLIC_FLIP: &str = "public-flip check: not checked (no network access)";
const USAGE: &str = "usage: oxidepm sentinel-scan status | items [ID] | sent | resolve ID | wrong ID | scan-now | stats | canary new NAME | canary list | canary remove NAME";

struct Runner<O = Confined> {
    scanner: Scanner<O>,
    interval: u32,
}

impl Runner<Confined> {
    fn load(state: &Path) -> std::io::Result<Self> {
        let config = Config::load(state)?;
        Ok(Self {
            scanner: Scanner::open(state, &config, now_ms())?,
            interval: config.poll_interval_secs,
        })
    }
}

impl<O: Opener> Runner<O> {
    fn command(&mut self, path: &Path, args: Vec<String>, dry_run: bool) -> Reply {
        match args.as_slice() {
            [op] if matches!(op.as_str(), "items" | "sent" | "stats") => {}
            [op, _] if matches!(op.as_str(), "items" | "resolve" | "wrong" | "canary") => {}
            [op, _, _] if op == "canary" => {}
            _ => return Reply::error(2, USAGE),
        }
        let command = match Command::parse(args) {
            Ok(command) => command,
            Err(reply) => return reply,
        };
        let policy = self.scanner.policy();
        let status = PollStatus {
            source: Source::Ready,
            interval: self.interval,
            keyring: None,
        };
        let result = if dry_run {
            Store::preview(path)
                .and_then(|mut store| command.run(&mut store, status, now_ms(), policy, true))
        } else {
            command.run(self.scanner.store_mut(), status, now_ms(), policy, false)
        };
        result.unwrap_or_else(|_| Reply::error(1, "Could not use the repository scan state."))
    }
}

fn status(interval: u32, snapshot: Snapshot) -> Reply {
    let mut text = format!("Repository scan interval: {}s\n{PUBLIC_FLIP}\n", interval);
    let mut data = json!({
        "poll_interval_secs": interval,
        "public_flip": "not_checked",
        "refused": [],
        "reflog_gaps": {},
        "scanned": 0,
        "scan_active": snapshot.active,
        "diff": {},
        "canary_files_not_checked": {},
    });
    if let Some(report) = &snapshot.report {
        text.push_str(&report_text(report));
        data["refused"] = json!(report.refused);
        data["reflog_gaps"] = json!(report.reflog_gaps);
        data["scanned"] = json!(report.scanned);
        data["diff"] = json!(report.diff);
        data["canary_files_not_checked"] = json!(report.canary_files_not_checked);
    }
    if snapshot.report.is_none() {
        text.push_str("No repository scan has completed yet.\n");
    }
    if snapshot.active {
        text.push_str("A repository scan is in progress.\n");
    }
    if snapshot.scan_error {
        text.push_str("The latest scan could not be committed.\n");
    }
    data["scan_error"] = json!(snapshot.scan_error);
    Reply::ok(text, data)
}

fn report_text(report: &ScanReport) -> String {
    use std::fmt::Write as _;

    let mut text = format!("Scanned {} repositories.\n", report.scanned);
    for label in &report.refused {
        writeln!(text, "{label}: scan_refused").expect("write to string");
    }
    for (label, diff) in &report.diff {
        if diff.commits_scanned != 0 || diff.skipped_blobs != 0 {
            writeln!(
                text,
                "{label}: {} commits scanned, {} blobs skipped",
                diff.commits_scanned, diff.skipped_blobs
            )
            .expect("write to string");
        }
        if diff.commits_left != 0 {
            writeln!(
                text,
                "{label}: window truncated: {} commits left",
                diff.commits_left
            )
            .expect("write to string");
            if diff.remaining_is_lower_bound {
                writeln!(
                    text,
                    "{label}: more commits may remain beyond the recorded frontier"
                )
                .expect("write to string");
            }
        }
        if let Some(reason) = diff.not_checked {
            writeln!(text, "{label}: not checked: {reason}").expect("write to string");
        }
    }
    for (label, reason) in &report.reflog_gaps {
        writeln!(text, "{label}: push history gap ({reason})").expect("write to string");
    }
    for (canary, reason) in &report.canary_files_not_checked {
        writeln!(text, "Canary {canary}: not checked: {reason}").expect("write to string");
    }
    text
}

fn report_reply(report: &ScanReport) -> Reply {
    Reply::ok(report_text(report), json!(report))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

struct ScanService {
    interval: u32,
    worker: Option<Arc<Worker>>,
    timer: Mutex<Option<JoinHandle<()>>>,
}

impl ScanService {
    fn new(init: &InitializeParams) -> Self {
        let path = PathBuf::from(&init.paths.state);
        let Ok(runner) = Runner::load(&path) else {
            eprintln!("sentinel-scan: could not load the configuration or state");
            return Self {
                interval: 0,
                worker: None,
                timer: Mutex::new(None),
            };
        };
        Self::start(path, runner)
    }

    fn start(path: PathBuf, runner: Runner<impl Opener + Send + 'static>) -> Self {
        let seconds = runner.interval;
        let worker = Worker::start(path, runner);
        let periodic = Arc::clone(&worker);
        let timer = tokio::spawn(async move {
            let mut timer = interval(Duration::from_secs(seconds.into()));
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                timer.tick().await;
                let _ = periodic.scan();
            }
        });
        Self {
            interval: seconds,
            worker: Some(worker),
            timer: Mutex::new(Some(timer)),
        }
    }
}

async fn scan_now(worker: &Worker) -> Reply {
    let mut wait = match worker.scan() {
        Ok(wait) => wait,
        Err(error) => return error.reply(),
    };
    loop {
        let result = wait.borrow_and_update().clone();
        if let Some(result) = result {
            return match result {
                Ok(report) => report_reply(&report),
                Err(error) => error.reply(),
            };
        }
        if wait.changed().await.is_err() {
            return ScanError::Stopping.reply();
        }
    }
}

#[async_trait]
impl Service for ScanService {
    async fn event(self: Arc<Self>, _: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let Some(worker) = &self.worker else {
            return Reply::error(
                1,
                "Could not load the repository scan configuration or state.",
            )
            .send(out);
        };
        let reply = match call.argv.as_slice() {
            [op] if op == "status" => status(self.interval, worker.snapshot()),
            [op] if op == "scan-now" && call.dry_run => Reply::ok(
                "Would scan the configured repositories.\n".into(),
                json!({"dry_run": true}),
            ),
            [op] if op == "scan-now" => scan_now(worker).await,
            _ => worker.command(call).await,
        };
        reply.send(out)
    }

    async fn shutdown(self: Arc<Self>) {
        let timer = self
            .timer
            .lock()
            .expect("repository scan timer lock")
            .take();
        if let Some(timer) = timer {
            timer.abort();
            let _ = timer.await;
        }
        if let Some(worker) = &self.worker {
            worker.stop().await;
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Exit::Refused(error) = oxidepm_adapter_sdk::run_with_host(
        "sentinel-scan",
        env!("CARGO_PKG_VERSION"),
        |init, _host| ScanService::new(init),
    )
    .await
    {
        eprintln!("sentinel-scan: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod service_tests;
