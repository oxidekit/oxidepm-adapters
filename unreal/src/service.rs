//! The adapter's service: the `unreal` verb (run one program and report) and the runtime.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{
    EventParams, InvokeParams, InvokeResult, PlanParams, PlanResult, PrepareParams, PrepareResult,
};
use oxidepm_adapter_proto::ErrorObject;
use oxidepm_adapter_sdk::{Host, Output, RuntimeProvider, Service};
use serde_json::json;

use crate::flags::Kind;
use crate::gate::{self, FailKind, GateOpts, GatedResult};
use crate::run::{self, Request};
use crate::runtime::Unreal;
use crate::{fixtures, package, retention};

pub struct Adapter {
    state: PathBuf,
    host: Host,
}

enum Verb {
    Unreal,
    Package,
    Fixture,
}

impl Adapter {
    pub fn new(state: PathBuf, host: Host) -> Self {
        Self { state, host }
    }
}

pub const USAGE: &str = "usage: unreal <ubt|uat|editor-cmd|game> [--engine DIR] [--exe FILE] [--project FILE] [--work DIR]
              [--timeout SECS] [--target NAME] [--platform NAME] [--config NAME]
              [--commandlet NAME] [--engine-version X.Y]
              [--slots N] [--max-load X] [--min-mem-gib X] [--min-swap-gib X]
              [--wait SECS] [--retries N] [-- ARGS...]
  ubt, uat, editor-cmd run the engine program found in --engine (an absolute path);
  game runs --exe, a packaged game inside the project directory.
  --project, --exe and --work stay inside the directory the command is run in.
  Engine commands wait for a heavy slot and an engine lock. --slots is 1 to 4 (default 1).
  Set optional one-minute load and free memory or swap thresholds (0 disables a threshold).
  --wait is 1 to 3300 seconds (default 1800). --retries is 0 to 10 (default 5).
";

const MAX_TIMEOUT_SECS: u64 = 3600;
const DEFAULT_TIMEOUT_SECS: u64 = 3600;

static STOPPING: AtomicBool = AtomicBool::new(false);

fn bounded(name: &str, value: &str, min: u64, max: u64) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("{name} must be an integer from {min} to {max}"))
}

fn threshold(name: &str, value: &str) -> Result<f64, String> {
    value
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| format!("{name} must be a finite non-negative number"))
}

fn parse(call: &InvokeParams, state: &Path) -> Result<(Request, GateOpts), String> {
    let mut args = call.argv.iter();
    let kind_name = args.next().ok_or("a kind is needed")?;
    let kind = Kind::parse(kind_name)
        .ok_or_else(|| format!("{kind_name:?} is not one of ubt, uat, editor-cmd, game"))?;
    let mut req = Request {
        kind,
        cwd: PathBuf::from(&call.cwd),
        state: state.to_path_buf(),
        engine: None,
        exe: None,
        project: None,
        work: PathBuf::from(".oxidepm/unreal"),
        timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
        target: None,
        platform: "Linux".to_string(),
        config: "Development".to_string(),
        commandlet: None,
        engine_version: None,
        extra: Vec::new(),
        dry_run: call.dry_run,
        project_run: None,
    };
    let mut gate = GateOpts::default();
    while let Some(arg) = args.next() {
        if arg == "--" {
            req.extra = args.cloned().collect();
            break;
        }
        let mut value = |name: &str| -> Result<String, String> {
            args.next()
                .cloned()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match arg.as_str() {
            "--engine" => req.engine = Some(PathBuf::from(value("--engine")?)),
            "--exe" => req.exe = Some(PathBuf::from(value("--exe")?)),
            "--project" => req.project = Some(PathBuf::from(value("--project")?)),
            "--work" => req.work = PathBuf::from(value("--work")?),
            "--target" => req.target = Some(value("--target")?),
            "--platform" => req.platform = value("--platform")?,
            "--config" => req.config = value("--config")?,
            "--commandlet" => req.commandlet = Some(value("--commandlet")?),
            "--engine-version" => req.engine_version = Some(value("--engine-version")?),
            "--timeout" => {
                let secs: u64 = value("--timeout")?
                    .parse()
                    .map_err(|_| "--timeout must be a number of seconds".to_string())?;
                if secs == 0 || secs > MAX_TIMEOUT_SECS {
                    return Err(format!("--timeout must be 1 to {MAX_TIMEOUT_SECS} seconds"));
                }
                req.timeout = Duration::from_secs(secs);
            }
            "--slots" => gate.slots = bounded(arg, &value(arg)?, 1, 4)? as u8,
            "--max-load" => gate.max_load = threshold(arg, &value(arg)?)?,
            "--min-mem-gib" => gate.min_mem_gib = threshold(arg, &value(arg)?)?,
            "--min-swap-gib" => gate.min_swap_gib = threshold(arg, &value(arg)?)?,
            "--wait" => gate.wait = Duration::from_secs(bounded(arg, &value(arg)?, 1, 3300)?),
            "--retries" => gate.retries = bounded(arg, &value(arg)?, 0, 10)? as u8,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    for (name, text) in [("--platform", &req.platform), ("--config", &req.config)] {
        if !text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(format!("{name} must be letters, digits and underscores"));
        }
    }
    for (name, text) in [("--target", &req.target), ("--commandlet", &req.commandlet)] {
        if let Some(text) = text {
            if !text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
            {
                return Err(format!(
                    "{name} must be letters, digits, underscores and dots"
                ));
            }
        }
    }
    Ok((req, gate))
}

fn fail(out: &Output, code: i32, why: String) -> InvokeResult {
    out.stderr(format!("unreal: {why}\n"));
    InvokeResult {
        exit_code: code,
        result: Some(json!({ "ok": false, "error": why })),
    }
}

fn invoke_blocking(call: InvokeParams, state: &Path, out: &Output) -> InvokeResult {
    if matches!(call.argv.as_slice(), [flag] if flag == "--help" || flag == "-h") {
        out.stdout(USAGE);
        return InvokeResult {
            exit_code: 0,
            result: Some(json!({ "usage": USAGE })),
        };
    }
    let (req, opts) = match parse(&call, state) {
        Ok(parsed) => parsed,
        Err(why) => return fail(out, 2, format!("{why}\n{USAGE}")),
    };
    let result = if req.kind == Kind::Game {
        run::run(&req, &STOPPING).map(GatedResult::from)
    } else {
        gate::run_gated(&req, &opts, out, &STOPPING)
    };
    let result = match result {
        Ok(result) => result,
        Err(run::Refused(why)) => return fail(out, 2, why),
    };
    if let Some(error) = &result.error {
        out.stderr(format!("unreal: {error}\n"));
    }
    let run = &result.run;
    for warning in &run.warnings {
        out.stderr(format!("unreal: warning: {warning}\n"));
    }
    let verdict = if run.dry_run {
        "dry run, nothing started".to_string()
    } else {
        match result.fail_kind {
            Some(FailKind::Timeout) => "stopped at the time limit".to_string(),
            Some(FailKind::Wait) => "stopped before completion".to_string(),
            Some(FailKind::Conflict) => "conflict".to_string(),
            Some(FailKind::Build) => format!(
                "failed (exit code {:?}) after {:.1}s",
                run.exit_code, run.wall_s
            ),
            None => format!("ok in {:.1}s", run.wall_s),
        }
    };
    out.stdout(format!("unreal {}: {verdict}\n", run.kind));
    if run.dry_run {
        out.stdout(format!("would run: {}\n", run.argv.join(" ")));
        if let Some(plan) = &result.gate {
            let slots = plan
                .heavy_slots
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>();
            out.stdout(format!("would lock one heavy slot: {}\n", slots.join(", ")));
            out.stdout(format!(
                "would lock engine: {}\n",
                plan.engine_lock.display()
            ));
            out.stdout(format!(
                "would wait for locks and resource limits for up to {} s (load {}, available memory {} GiB, free swap {} GiB; 0 disables the limit)\n",
                plan.wait_secs, plan.max_load, plan.min_mem_gib, plan.min_swap_gib
            ));
            out.stdout(format!(
                "would retry conflicts up to {} times\n",
                plan.retries
            ));
        }
    } else if !run.log.is_empty() {
        out.stdout(format!("log: {}\n", run.log));
        for line in &run.key_lines {
            out.stdout(format!("  {line}\n"));
        }
    }
    InvokeResult {
        exit_code: if run.ok || run.dry_run { 0 } else { 1 },
        result: serde_json::to_value(&result).ok(),
    }
}

#[async_trait]
impl Service for Adapter {
    async fn event(self: Arc<Self>, _: EventParams) {}
    async fn shutdown(self: Arc<Self>) {
        STOPPING.store(true, Ordering::Relaxed);
    }

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let verb = match call.verb.as_str() {
            "unreal" => Verb::Unreal,
            "unreal-package" => Verb::Package,
            "unreal-fixture" => Verb::Fixture,
            _ => return fail(&out, 2, format!("unknown verb {:?}", call.verb)),
        };
        let heartbeat_verb = match verb {
            Verb::Unreal => None,
            Verb::Package => Some("unreal-package"),
            Verb::Fixture => Some("unreal-fixture"),
        };
        let progress = out.clone();
        let mut blocking = tokio::task::spawn_blocking(move || match verb {
            Verb::Unreal => invoke_blocking(call, &self.state, &out),
            Verb::Package => match call.argv.as_slice() {
                [verb, args @ ..] if verb == "retain" => {
                    retention::invoke(args, &call, &self.state, &self.host, &out, &STOPPING)
                }
                _ => package::invoke(&call, &self.state, &out, &STOPPING),
            },
            Verb::Fixture => fixtures::invoke(&call, &self.state, &out, &STOPPING),
        });
        let result = if let Some(name) = heartbeat_verb {
            // Quiet package phases and fixtures still have to keep the daemon's relay open.
            let interval = Duration::from_secs(30);
            let mut heartbeat =
                tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
            loop {
                tokio::select! {
                    result = &mut blocking => break result,
                    _ = heartbeat.tick() => progress.stderr(format!("{name}: still working\n")),
                }
            }
        } else {
            blocking.await
        };
        result.unwrap_or_else(|_| InvokeResult {
            exit_code: 1,
            result: Some(json!({ "ok": false, "error": "the run did not finish" })),
        })
    }

    async fn runtime_prepare(
        self: Arc<Self>,
        params: PrepareParams,
    ) -> Result<PrepareResult, ErrorObject> {
        Unreal
            .prepare(&params)
            .map_err(|e| ErrorObject::new(-32602, e.0))
    }

    async fn runtime_plan(self: Arc<Self>, params: PlanParams) -> Result<PlanResult, ErrorObject> {
        Unreal
            .plan(&params)
            .map_err(|e| ErrorObject::new(-32602, e.0))
    }
}
