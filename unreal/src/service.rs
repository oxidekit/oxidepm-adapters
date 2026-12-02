//! The adapter's service: the `unreal` verb (run one program and report) and the runtime.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{
    EventParams, InvokeParams, InvokeResult, PlanParams, PlanResult, PrepareParams, PrepareResult,
};
use oxidepm_adapter_proto::ErrorObject;
use oxidepm_adapter_sdk::{Output, RuntimeProvider, Service};
use serde_json::json;

use crate::flags::Kind;
use crate::run::{self, Request};
use crate::runtime::Unreal;

pub struct Adapter {
    state: PathBuf,
}

impl Adapter {
    pub fn new(state: PathBuf) -> Self {
        Self { state }
    }
}

pub const USAGE: &str = "usage: unreal <ubt|uat|editor-cmd|game> [--engine DIR] [--exe FILE] [--project FILE] [--work DIR]
              [--timeout SECS] [--target NAME] [--platform NAME] [--config NAME]
              [--commandlet NAME] [--engine-version X.Y] [-- ARGS...]
  ubt, uat, editor-cmd run the engine program found in --engine (an absolute path);
  game runs --exe, a packaged game inside the project directory.
  --project, --exe and --work stay inside the directory the command is run in.
";

const MAX_TIMEOUT_SECS: u64 = 3600;
const DEFAULT_TIMEOUT_SECS: u64 = 3600;

fn parse(call: &InvokeParams, state: &Path) -> Result<Request, String> {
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
    };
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
    Ok(req)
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
    let req = match parse(&call, state) {
        Ok(req) => req,
        Err(why) => return fail(out, 2, format!("{why}\n{USAGE}")),
    };
    let result = match run::run(&req) {
        Ok(result) => result,
        Err(run::Refused(why)) => return fail(out, 2, why),
    };
    for warning in &result.warnings {
        out.stderr(format!("unreal: warning: {warning}\n"));
    }
    let verdict = if result.dry_run {
        "dry run, nothing started".to_string()
    } else if result.timed_out {
        "stopped at the time limit".to_string()
    } else if result.ok {
        format!("ok in {:.1}s", result.wall_s)
    } else {
        format!(
            "failed (exit code {:?}) after {:.1}s",
            result.exit_code, result.wall_s
        )
    };
    out.stdout(format!("unreal {}: {verdict}\n", result.kind));
    if result.dry_run {
        out.stdout(format!("would run: {}\n", result.argv.join(" ")));
    } else {
        out.stdout(format!("log: {}\n", result.log));
        for line in &result.key_lines {
            out.stdout(format!("  {line}\n"));
        }
    }
    InvokeResult {
        exit_code: if result.ok || result.dry_run { 0 } else { 1 },
        result: serde_json::to_value(&result).ok(),
    }
}

#[async_trait]
impl Service for Adapter {
    async fn event(self: Arc<Self>, _: EventParams) {}
    async fn shutdown(self: Arc<Self>) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let blocking =
            tokio::task::spawn_blocking(move || invoke_blocking(call, &self.state, &out));
        blocking.await.unwrap_or_else(|_| InvokeResult {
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
