//! The verbs: `runs` (list, show, verify and a no-op run) and `runs-exec`.

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use oxidepm_adapter_proto::messages::InvokeParams;
use serde_json::{json, Value};

use crate::caps::{spawn_group, supervise, CapKind, Caps, Ended, MoneyCap};
use crate::files::{open_private, private_dir};
use crate::record::{scope_hash, view, Identity, Record, State, Store};
use crate::skeleton::{
    execute as run_skeleton, valid_campaign, Outcome, Phases, Request, RunError, Verdict,
};
use crate::STOPPING;

pub struct Reply {
    pub text: String,
    pub exit_code: i32,
    pub data: Value,
}

fn usage(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, text.to_string())
}

const RUNS_USAGE: &str =
    "usage: runs list [--campaign NAME] [--limit N] | show RUN_ID | verify | noop CAMPAIGN";
const EXEC_USAGE: &str = "usage: runs-exec CAMPAIGN [--wall SECS] [--money-cap N --unit-cost N --unit-secs N] [--source ID] [--tree HASH] -- PROGRAM [ARGS...]";

pub fn execute(state: &Path, call: &InvokeParams) -> io::Result<Reply> {
    match call.verb.as_str() {
        "runs" => runs(state, call),
        "runs-exec" => exec(state, call),
        _ => Err(usage("unknown verb")),
    }
}

/// Pull `--name VALUE` out of `args`.
fn option(args: &mut Vec<String>, name: &str) -> io::Result<Option<String>> {
    let Some(at) = args.iter().position(|a| a == name) else {
        return Ok(None);
    };
    if at + 1 >= args.len() {
        return Err(usage(&format!("{name} needs a value")));
    }
    let value = args.remove(at + 1);
    args.remove(at);
    Ok(Some(value))
}

fn number(args: &mut Vec<String>, name: &str) -> io::Result<Option<u64>> {
    option(args, name)?
        .map(|v| {
            v.parse::<u64>()
                .map_err(|_| usage(&format!("{name} must be a whole number")))
        })
        .transpose()
}

/// An id the caller names (a commit, a tree hash): short, printable, no spaces.
fn label(args: &mut Vec<String>, name: &str) -> io::Result<Option<String>> {
    let value = option(args, name)?;
    if let Some(v) = &value {
        let ok = !v.is_empty()
            && v.len() <= 128
            && v.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':')
            });
        if !ok {
            return Err(usage(&format!("{name} must be 1 to 128 plain characters")));
        }
    }
    Ok(value)
}

fn no_more(args: &[String], text: &str) -> io::Result<()> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(usage(text))
    }
}

fn runs(state: &Path, call: &InvokeParams) -> io::Result<Reply> {
    let mut args = call.argv.clone();
    if args.is_empty() {
        return Err(usage(RUNS_USAGE));
    }
    let sub = args.remove(0);
    match sub.as_str() {
        "list" => {
            let campaign = option(&mut args, "--campaign")?;
            let limit = number(&mut args, "--limit")?.unwrap_or(50).clamp(1, 500) as usize;
            no_more(&args, RUNS_USAGE)?;
            if campaign.as_deref().is_some_and(|c| !valid_campaign(c)) {
                return Err(usage("not a campaign name"));
            }
            let store = Store::open(state)?;
            let runs: Vec<Record> = store
                .runs(campaign.as_deref())?
                .into_iter()
                .take(limit)
                .collect();
            let text: String = runs
                .iter()
                .map(|r| {
                    format!(
                        "{} {} {} {:?}\n",
                        r.run.run_id, r.run.campaign, r.run.verb, r.state
                    )
                })
                .collect();
            Ok(Reply {
                text: if text.is_empty() {
                    "no runs\n".into()
                } else {
                    text
                },
                exit_code: 0,
                data: json!({"runs": runs.iter().map(view).collect::<Vec<_>>()}),
            })
        }
        "show" => {
            if args.len() != 1 {
                return Err(usage(RUNS_USAGE));
            }
            let history = Store::open(state)?.history(&args[0])?;
            if history.is_empty() {
                return Err(usage("no such run"));
            }
            let last = history.last().expect("not empty");
            Ok(Reply {
                text: format!(
                    "{} {} {:?}\n",
                    last.run.run_id, last.run.campaign, last.state
                ),
                exit_code: 0,
                data: json!({"records": history.iter().map(view).collect::<Vec<_>>()}),
            })
        }
        "verify" => {
            no_more(&args, RUNS_USAGE)?;
            let count = Store::open(state)?.verify()?;
            Ok(Reply {
                text: format!("{count} records, chain intact\n"),
                exit_code: 0,
                data: json!({"records": count}),
            })
        }
        "noop" => {
            let source = label(&mut args, "--source")?;
            let tree = label(&mut args, "--tree")?;
            if args.len() != 1 {
                return Err(usage(RUNS_USAGE));
            }
            let campaign = args.remove(0);
            if !valid_campaign(&campaign) {
                return Err(usage("not a campaign name"));
            }
            if call.dry_run {
                return Ok(dry(
                    &campaign,
                    &call.verb,
                    None,
                    Caps::new(None, None).map_err(|e| usage(&e))?,
                ));
            }
            let request = Request {
                verb: "noop".into(),
                scope_hash: scope_hash("noop", &campaign, Path::new(&call.cwd), &[]),
                campaign,
                source_id: source,
                tree_hash: tree,
                caps: Caps::new(None, None).map_err(|e| usage(&e))?,
            };
            finish(run_skeleton(&Store::open(state)?, request, &mut Noop))
        }
        _ => Err(usage(RUNS_USAGE)),
    }
}

struct Noop;

impl Phases for Noop {
    fn preflight(&mut self, _: &Identity) -> Result<(), String> {
        Ok(())
    }
    fn run(&mut self, _: &Identity) -> io::Result<Outcome> {
        Ok(Outcome {
            ended: Ended::Exited(0),
            detail: Value::Null,
        })
    }
    fn judge(&mut self, _: &Identity, _: &Outcome) -> Verdict {
        Verdict::Pass
    }
}

fn dry(campaign: &str, verb: &str, command: Option<&[String]>, caps: Caps) -> Reply {
    Reply {
        text: format!(
            "dry run: would run {verb} for campaign {campaign}; nothing was started or recorded\n"
        ),
        exit_code: 0,
        data: json!({"dry_run": true, "campaign": campaign, "verb": verb, "command": command, "caps": caps}),
    }
}

fn finish(result: Result<Record, RunError>) -> io::Result<Reply> {
    match result {
        Ok(record) => {
            let ok = record.state == State::Passed;
            Ok(Reply {
                text: format!("run {} {:?}\n", record.run.run_id, record.state),
                exit_code: if ok { 0 } else { 1 },
                data: view(&record),
            })
        }
        Err(RunError::Busy(record)) => Ok(Reply {
            text: format!(
                "campaign {} already has an active run\n",
                record.run.campaign
            ),
            exit_code: 1,
            data: view(&record),
        }),
        Err(RunError::Io(error)) => Err(error),
    }
}

fn exec(state: &Path, call: &InvokeParams) -> io::Result<Reply> {
    let mut args = call.argv.clone();
    let Some(split) = args.iter().position(|a| a == "--") else {
        return Err(usage(EXEC_USAGE));
    };
    let command: Vec<String> = args.split_off(split).into_iter().skip(1).collect();
    if command.is_empty() || command.iter().any(|a| a.contains('\0')) {
        return Err(usage(EXEC_USAGE));
    }
    let wall = number(&mut args, "--wall")?;
    let cap = number(&mut args, "--money-cap")?;
    let unit_cost = number(&mut args, "--unit-cost")?;
    let unit_secs = number(&mut args, "--unit-secs")?;
    let source = label(&mut args, "--source")?;
    let tree = label(&mut args, "--tree")?;
    let money = match (cap, unit_cost, unit_secs) {
        (None, None, None) => None,
        (Some(cap), Some(unit_cost), Some(unit_secs)) => Some(MoneyCap {
            cap,
            unit_cost,
            unit_secs,
        }),
        _ => {
            return Err(usage(
                "--money-cap, --unit-cost and --unit-secs go together",
            ))
        }
    };
    if args.len() != 1 {
        return Err(usage(EXEC_USAGE));
    }
    let campaign = args.remove(0);
    if !valid_campaign(&campaign) {
        return Err(usage("not a campaign name"));
    }
    let caps = Caps::new(wall, money).map_err(|e| usage(&e))?;
    let work_dir = PathBuf::from(&call.cwd);
    if !work_dir.is_absolute() || !work_dir.is_dir() {
        return Err(usage("the working directory is not an absolute directory"));
    }
    if call.dry_run {
        return Ok(dry(&campaign, &call.verb, Some(&command), caps));
    }
    let store = Store::open(state)?;
    let request = Request {
        verb: "runs-exec".into(),
        scope_hash: scope_hash("runs-exec", &campaign, &work_dir, &command),
        campaign,
        source_id: source,
        tree_hash: tree,
        caps,
    };
    let mut phases = Exec {
        command,
        work_dir,
        logs: store.dir().join("logs"),
    };
    finish(run_skeleton(&store, request, &mut phases))
}

struct Exec {
    command: Vec<String>,
    work_dir: PathBuf,
    logs: PathBuf,
}

impl Phases for Exec {
    fn preflight(&mut self, _: &Identity) -> Result<(), String> {
        private_dir(&self.logs).map_err(|e| format!("the log directory is not usable: {e}"))
    }

    fn run(&mut self, run: &Identity) -> io::Result<Outcome> {
        let path = self.logs.join(format!("{}.log", run.run_id));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let log = open_private(&path, &mut opts)?;
        let mut command = Command::new(&self.command[0]);
        command.args(&self.command[1..]).current_dir(&self.work_dir);
        let mut child = spawn_group(&mut command, &log)?;
        let supervised = supervise(&mut child, &run.caps, &STOPPING)?;
        let (exit_code, signal) = match supervised.ended {
            Ended::Exited(code) => (Some(code), None),
            Ended::Signaled(signal) => (None, Some(signal)),
            _ => (None, None),
        };
        Ok(Outcome {
            ended: supervised.ended,
            detail: json!({
                "exit_code": exit_code,
                "signal": signal,
                "elapsed_ms": supervised.elapsed.as_millis() as u64,
                "spent": supervised.spent,
                "log": format!("runs/logs/{}.log", run.run_id),
                "log_bytes": log.metadata().map(|m| m.len()).unwrap_or(0),
            }),
        })
    }

    fn judge(&mut self, _: &Identity, outcome: &Outcome) -> Verdict {
        match outcome.ended {
            Ended::Exited(0) => Verdict::Pass,
            Ended::Exited(code) => Verdict::Fail(format!("the program exited with code {code}")),
            Ended::Signaled(signal) => {
                Verdict::Fail(format!("the program was ended by signal {signal}"))
            }
            Ended::Capped(CapKind::Wall) | Ended::Capped(CapKind::Money) | Ended::Aborted => {
                Verdict::Fail("the run was stopped".into())
            }
        }
    }
}
