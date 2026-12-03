//! Repeated test runs and per-test results.

mod command;
mod parse;
mod scan;

pub use parse::{Parsed, Parser, TestResult};
use scan::{scan, Config, ScanResult};

use std::io;
use std::path::Path;
use std::time::Duration;

use oxidepm_adapter_proto::messages::InvokeParams;
use serde_json::json;

use crate::skeleton::valid_campaign;
use crate::verbs::{exec_option, usage, Reply};

const USAGE: &str = "usage: runs-flaky scan NAME [--runs N] [--format cargo|tap|regex] [--line-regex RE] [--timeout SECS] [--budget SECS] -- PROGRAM [ARGS...] | known add NAME TEST --reason TEXT --expires YYYY-MM-DD | known list NAME | known remove NAME TEST | history NAME [--last N]";

struct ScanRequest {
    runs: u16,
    format: String,
    pattern: Option<String>,
    timeout: u64,
    budget: u64,
    command: Vec<String>,
}

impl ScanRequest {
    fn parse(args: &[String]) -> io::Result<Self> {
        let Some(split) = args.iter().position(|arg| arg == "--") else {
            return Err(usage(USAGE));
        };
        let (options, command) = args.split_at(split);
        let command = &command[1..];
        if command.is_empty() || command.iter().any(|arg| arg.contains('\0')) {
            return Err(usage(USAGE));
        }
        let mut options = options.to_vec();
        let runs = whole(&mut options, "--runs", 20, 200)? as u16;
        let format = exec_option(&mut options, "--format")?.unwrap_or_else(|| "cargo".into());
        let pattern = exec_option(&mut options, "--line-regex")?;
        Parser::new(&format, pattern.as_deref())?;
        let timeout = whole(&mut options, "--timeout", 600, 3300)?;
        let budget = whole(&mut options, "--budget", 3000, 3300)?;
        if !options.is_empty() {
            return Err(usage(USAGE));
        }
        Ok(Self {
            runs,
            format,
            pattern,
            timeout,
            budget,
            command: command.to_vec(),
        })
    }

    fn plan(&self, name: &str) -> Reply {
        Reply {
            text: format!(
                "dry run: would run the command up to {} times for {name}\n",
                self.runs
            ),
            exit_code: 0,
            data: json!({
                "dry_run": true,
                "name": name,
                "runs": self.runs,
                "format": self.format,
                "line_regex": self.pattern,
                "timeout_secs": self.timeout,
                "budget_secs": self.budget,
                "command": self.command,
            }),
        }
    }
}

fn whole(args: &mut Vec<String>, flag: &str, default: u64, max: u64) -> io::Result<u64> {
    let Some(value) = exec_option(args, flag)? else {
        return Ok(default);
    };
    value
        .parse()
        .ok()
        .filter(|value| (1..=max).contains(value))
        .ok_or_else(|| usage(&format!("{flag} must be a whole number from 1 to {max}")))
}

fn check_name(name: &str) -> io::Result<()> {
    if !valid_campaign(name) {
        return Err(usage("not a scan name"));
    }
    Ok(())
}

pub(crate) fn invoke(state: &Path, call: &InvokeParams) -> io::Result<Reply> {
    let [sub, name, args @ ..] = call.argv.as_slice() else {
        return Err(usage(USAGE));
    };
    match sub.as_str() {
        "scan" => {
            check_name(name)?;
            let request = ScanRequest::parse(args)?;
            if call.dry_run {
                return Ok(request.plan(name));
            }
            run_scan(state, Path::new(&call.cwd), name, &request)
        }
        "history" => {
            check_name(name)?;
            Err(io::Error::other("scan history is unavailable"))
        }
        "known" if matches!(name.as_str(), "add" | "remove" | "list") => {
            let campaign = args.first().ok_or_else(|| usage(USAGE))?;
            check_name(campaign)?;
            Err(io::Error::other("known test storage is unavailable"))
        }
        _ => Err(usage(USAGE)),
    }
}

fn run_scan(state: &Path, cwd: &Path, name: &str, request: &ScanRequest) -> io::Result<Reply> {
    let parser = Parser::new(&request.format, request.pattern.as_deref())?;
    let runner = command::CommandRunner::new(state, cwd, &request.command, parser)?;
    let config = Config::new(
        request.runs,
        Duration::from_secs(request.timeout),
        Duration::from_secs(request.budget),
    )?;
    let result = scan(&config, &runner)?;
    scan_reply(name, &result)
}

fn scan_reply(name: &str, result: &ScanResult) -> io::Result<Reply> {
    let mut text = format!(
        "scan {name}: completed {} of {} runs, {} unparsed\n",
        result.runs_done, result.runs_requested, result.unparsed
    );
    if result.incomplete {
        text.push_str("scan incomplete\n");
    }
    let selected = result.tests.iter().take(50).collect::<Vec<_>>();
    for test in &selected {
        let status = serde_json::to_value(test.verdict)?;
        use std::fmt::Write;
        let rate = test
            .pass_rate
            .map_or_else(|| "n/a".to_string(), |rate| format!("{:.1}%", rate * 100.0));
        let _ = writeln!(
            text,
            "{} {} {rate}",
            test.name,
            status.as_str().unwrap_or_default()
        );
    }
    Ok(Reply {
        text,
        exit_code: i32::from(!result.passed()),
        data: json!({
            "runs_requested": result.runs_requested,
            "runs_done": result.runs_done,
            "incomplete": result.incomplete,
            "unparsed": result.unparsed,
            "runs": result.runs,
            "tests": selected,
            "tests_total": result.tests.len(),
            "expired_known": result.expired_known.iter().take(50).collect::<Vec<_>>(),
        }),
    })
}
