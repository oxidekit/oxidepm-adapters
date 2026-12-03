//! Repeated test runs and per-test results.

mod command;
mod parse;
mod scan;
mod storage;

pub use parse::{Parsed, Parser, TestResult};
pub use scan::{scan, Config, Run, RunSummary, Runner, ScanResult, TestSummary, Verdict};

use std::fmt::Write;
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
            history(state, name, args)
        }
        "known" => known(state, name, args, call.dry_run),
        _ => Err(usage(USAGE)),
    }
}

fn run_scan(state: &Path, cwd: &Path, name: &str, request: &ScanRequest) -> io::Result<Reply> {
    let parser = Parser::new(&request.format, request.pattern.as_deref())?;
    let runner = command::CommandRunner::new(state, cwd, &request.command, parser)?;
    let mut config = Config::new(
        request.runs,
        Duration::from_secs(request.timeout),
        Duration::from_secs(request.budget),
    )?;
    let mut store = storage::Store::at(state, name);
    store.lock()?;
    if let Some(mut history) = store.history()? {
        config.previously_passing = history.previous_passes()?;
    }
    let today = chrono::Utc::now().date_naive();
    config.known = store
        .known()?
        .into_iter()
        .map(|(test, entry)| (test, today > entry.expires))
        .collect();
    let result = scan(&config, &runner)?;
    store.save(&result)?;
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
    let noteworthy =
        |test: &&TestSummary| !matches!(test.verdict, Verdict::Pass | Verdict::Ignored);
    let selected = result
        .tests
        .iter()
        .filter(noteworthy)
        .chain(result.tests.iter().filter(|test| !noteworthy(test)))
        .take(50)
        .collect::<Vec<_>>();
    for test in &selected {
        let status = serde_json::to_value(test.verdict)?;
        let rate = test
            .pass_rate
            .map_or_else(|| "n/a".to_string(), |rate| format!("{:.1}%", rate * 100.0));
        let _ = write!(
            text,
            "{} {} {rate}",
            test.name,
            status.as_str().unwrap_or_default()
        );
        if !test.failed_runs.is_empty() {
            let _ = write!(text, " failed on runs {:?}", test.failed_runs);
        }
        text.push('\n');
    }
    if result.tests.len() > selected.len() {
        let _ = writeln!(
            text,
            "{} tests in flaky/{name}/latest-scan.json",
            result.tests.len()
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
            "report_path": format!("flaky/{name}/latest-scan.json"),
            "expired_known": result.expired_known.iter().take(50).collect::<Vec<_>>(),
        }),
    })
}

fn known(state: &Path, sub: &str, args: &[String], dry_run: bool) -> io::Result<Reply> {
    let [name, rest @ ..] = args else {
        return Err(usage(USAGE));
    };
    check_name(name)?;
    let mut store = storage::Store::at(state, name);
    match (sub, rest) {
        ("list", []) => {
            let list = store.known()?;
            let today = chrono::Utc::now().date_naive();
            let known: Vec<_> = list
                .values()
                .take(30)
                .map(|entry| {
                    json!({
                        "test": entry.test,
                        "reason": entry.reason,
                        "expires": entry.expires,
                        "added_ms": entry.added_ms,
                        "expired": today > entry.expires,
                    })
                })
                .collect();
            let mut text = String::new();
            for entry in list.values().take(30) {
                let expired = if today > entry.expires {
                    " (expired)"
                } else {
                    ""
                };
                let _ = writeln!(
                    text,
                    "{} {}{expired} {}",
                    entry.test, entry.expires, entry.reason
                );
            }
            if text.is_empty() {
                text.push_str("no known tests\n");
            } else if list.len() > known.len() {
                let _ = writeln!(
                    text,
                    "{} known tests in flaky/{name}/known.json",
                    list.len()
                );
            }
            Ok(Reply {
                text,
                exit_code: 0,
                data: json!({"known": known, "known_total": list.len(), "known_path": format!("flaky/{name}/known.json")}),
            })
        }
        ("add", [test, options @ ..]) => {
            let test = test_name(test)?;
            let mut options = options.to_vec();
            let reason = exec_option(&mut options, "--reason")?
                .ok_or_else(|| usage("known add requires --reason"))?;
            let expires = exec_option(&mut options, "--expires")?
                .ok_or_else(|| usage("known add requires --expires"))?;
            if !options.is_empty() {
                return Err(usage(USAGE));
            }
            let entry =
                storage::Known::new(test, &reason, &expires, chrono::Utc::now().date_naive())?;
            if dry_run {
                return Ok(Reply {
                    text: "dry run: would save the known test\n".into(),
                    exit_code: 0,
                    data: json!({"dry_run": true, "entry": entry}),
                });
            }
            store.lock()?;
            let mut list = store.known()?;
            let saved = json!(entry);
            list.insert(entry.test.clone(), entry);
            store.save_known(list)?;
            Ok(Reply {
                text: "saved known test\n".into(),
                exit_code: 0,
                data: saved,
            })
        }
        ("remove", [test]) => {
            let test = test_name(test)?;
            if dry_run {
                return Ok(Reply {
                    text: "dry run: would remove the known test\n".into(),
                    exit_code: 0,
                    data: json!({"dry_run": true, "test": test}),
                });
            }
            store.lock()?;
            let mut list = store.known()?;
            let removed = list.remove(&test).is_some();
            if removed {
                store.save_known(list)?;
            }
            Ok(Reply {
                text: if removed {
                    "removed known test\n"
                } else {
                    "no such known test\n"
                }
                .into(),
                exit_code: 0,
                data: json!({"test": test, "removed": removed}),
            })
        }
        _ => Err(usage(USAGE)),
    }
}

fn test_name(test: &str) -> io::Result<String> {
    let name = crate::summary::clean_text(test.trim());
    let name = name.trim();
    if name.is_empty() {
        return Err(usage("test name is empty"));
    }
    Ok(name.to_string())
}

fn history(state: &Path, name: &str, args: &[String]) -> io::Result<Reply> {
    let mut args = args.to_vec();
    let last = whole(&mut args, "--last", 20, 200)? as usize;
    if !args.is_empty() {
        return Err(usage(USAGE));
    }
    let store = storage::Store::at(state, name);
    let scans = match store.history()? {
        Some(mut history) => history.summaries(last)?,
        None => Vec::new(),
    };
    let mut text = String::new();
    for previous in &scans {
        let status = if previous.incomplete {
            "incomplete"
        } else if previous.passed {
            "pass"
        } else {
            "fail"
        };
        let _ = writeln!(
            text,
            "{} {}/{} {status}",
            previous.time_ms, previous.runs, previous.requested
        );
    }
    if text.is_empty() {
        text.push_str("no scans\n");
    }
    Ok(Reply {
        text,
        exit_code: 0,
        data: json!({"scans": scans, "history_path": format!("flaky/{name}/history.jsonl")}),
    })
}
