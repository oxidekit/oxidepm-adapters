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
use oxidepm_adapter_sentinel_scan::confine::Confined;
use oxidepm_adapter_sentinel_scan::repo::{ScanReport, Scanner};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

const PUBLIC_FLIP: &str = "public-flip check: not checked (no network access)";
const USAGE: &str = "usage: oxidepm sentinel-scan status | items [ID] | sent | resolve ID | wrong ID | scan-now | stats | canary new NAME | canary list | canary remove NAME";

struct Runner {
    scanner: Scanner<Confined>,
    interval: u32,
    report: Option<ScanReport>,
    scan_error: bool,
}

impl Runner {
    fn load(state: &Path) -> std::io::Result<Self> {
        let config = Config::load(state)?;
        Ok(Self {
            scanner: Scanner::open(state, &config, now_ms())?,
            interval: config.poll_interval_secs,
            report: None,
            scan_error: false,
        })
    }

    fn scan(&mut self) -> Reply {
        match self.scanner.scan(now_ms()) {
            Ok(report) => {
                self.scan_error = false;
                let now = report_reply(&report);
                self.report = Some(report);
                now
            }
            Err(_) => {
                self.scan_error = true;
                Reply::error(1, "Could not commit the repository scan.")
            }
        }
    }

    fn status(&self) -> Reply {
        let mut text = format!(
            "Repository scan interval: {}s\n{PUBLIC_FLIP}\n",
            self.interval
        );
        let mut data = json!({
            "poll_interval_secs": self.interval,
            "public_flip": "not_checked",
            "refused": [],
            "scanned": 0,
            "diff": {},
            "canary_files_not_checked": {},
        });
        if let Some(report) = &self.report {
            text.push_str(&report_text(report));
            data["refused"] = json!(report.refused);
            data["scanned"] = json!(report.scanned);
            data["diff"] = json!(report.diff);
            data["canary_files_not_checked"] = json!(report.canary_files_not_checked);
        }
        if self.scan_error {
            text.push_str("The latest scan could not be committed.\n");
        }
        data["scan_error"] = json!(self.scan_error);
        Reply::ok(text, data)
    }

    fn command(&mut self, path: &Path, args: Vec<String>, dry_run: bool) -> Reply {
        match args.as_slice() {
            [op] if op == "status" => return self.status(),
            [op] if op == "scan-now" => {
                return if dry_run {
                    Reply::ok(
                        "Would scan the configured repositories.\n".into(),
                        json!({"dry_run": true}),
                    )
                } else {
                    self.scan()
                };
            }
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
    path: PathBuf,
    runner: Option<Arc<Mutex<Runner>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ScanService {
    fn new(init: &InitializeParams) -> Self {
        let path = PathBuf::from(&init.paths.state);
        let Ok(runner) = Runner::load(&path) else {
            eprintln!("sentinel-scan: could not load the configuration or state");
            return Self {
                path,
                runner: None,
                task: Mutex::new(None),
            };
        };
        let seconds = runner.interval;
        let runner = Arc::new(Mutex::new(runner));
        let worker = Arc::clone(&runner);
        let task = tokio::spawn(async move {
            let mut timer = interval(Duration::from_secs(seconds.into()));
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                timer.tick().await;
                let _ = worker.lock().expect("repository scan lock").scan();
            }
        });
        Self {
            path,
            runner: Some(runner),
            task: Mutex::new(Some(task)),
        }
    }
}

#[async_trait]
impl Service for ScanService {
    async fn event(self: Arc<Self>, _: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let reply = match &self.runner {
            Some(runner) => runner.lock().expect("repository scan lock").command(
                &self.path,
                call.argv,
                call.dry_run,
            ),
            None => Reply::error(
                1,
                "Could not load the repository scan configuration or state.",
            ),
        };
        reply.send(out)
    }

    async fn shutdown(self: Arc<Self>) {
        let task = self.task.lock().expect("repository scan task lock").take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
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
