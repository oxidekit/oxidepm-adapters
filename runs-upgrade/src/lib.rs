//! Plan and perform approved rolling upgrades.

mod engine;
mod health;
mod journal;
mod plan;
mod project;
mod recovery;
mod report;
pub mod spec;
mod swap;

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs::{caps::MAX_WALL_SECS, skeleton::valid_campaign, STOPPING};
use oxidepm_adapter_runs_kit::{
    actor::require_human,
    approval::{Gate, HostCall},
};
use serde_json::{json, Value};

use crate::engine::Engine;
use crate::journal::Journal;
use crate::plan::Plan;
use crate::project::{load_spec, Project};
use crate::spec::invalid;

pub const NAME: &str = "runs-upgrade";
const USAGE: &str = "Usage: oxidepm [--dry-run] runs-upgrade rolling SPEC [--request | --approval ID]\n       oxidepm runs-upgrade resume SPEC [--request | --approval ID]\n       oxidepm runs-upgrade status NAME";

type Emit<'a> = dyn FnMut(OutputStream, &str) + 'a;

/// Run a relayed invocation from a blocking task on the adapter's runtime.
pub fn invoke(
    host: &dyn HostCall,
    state: &Path,
    call: InvokeParams,
    emit: &mut Emit<'_>,
) -> InvokeResult {
    match dispatch(host, state, &call, emit) {
        Ok((exit_code, result)) => InvokeResult {
            exit_code,
            result: Some(result),
        },
        Err(error) => {
            let text = error.to_string();
            let message = &text[..text.floor_char_boundary(2048)];
            emit(OutputStream::Stderr, message);
            InvokeResult {
                exit_code: 1,
                result: Some(json!({"error": message})),
            }
        }
    }
}

enum Action<'a> {
    Plan,
    Request,
    Apply(&'a str),
}

fn dispatch(
    host: &dyn HostCall,
    state: &Path,
    call: &InvokeParams,
    emit: &mut Emit<'_>,
) -> io::Result<(i32, Value)> {
    let deadline = Instant::now() + Duration::from_secs(MAX_WALL_SECS);
    require_human(&call.actor)
        .map_err(|message| io::Error::new(io::ErrorKind::PermissionDenied, message))?;
    let args: Vec<&str> = call.argv.iter().map(String::as_str).collect();
    let (verb, spec, action) = match args.as_slice() {
        [verb @ ("rolling" | "resume"), spec] => (*verb, *spec, Action::Plan),
        [verb @ ("rolling" | "resume"), spec, "--request"] => (*verb, *spec, Action::Request),
        [verb @ ("rolling" | "resume"), spec, "--approval", id] => {
            (*verb, *spec, Action::Apply(id))
        }
        ["status", name] if valid_campaign(name) => {
            let (code, report) = report::build(host, state, name)?;
            report::print(&report, emit);
            return Ok((code, report));
        }
        ["status", _] => return usage("invalid upgrade name", emit),
        [] | ["--help" | "-h"] => {
            emit(OutputStream::Stdout, USAGE);
            return Ok((0, json!({"usage": USAGE})));
        }
        _ => return usage(USAGE, emit),
    };
    if call.dry_run && !matches!(action, Action::Plan) {
        return Err(invalid("approval commands require a live invocation"));
    }
    // Hold a single adapter-state lock across preflight and execution. Different
    // upgrade names can name the same file, so a per-name lock is insufficient.
    let _lock = if matches!(action, Action::Apply(_)) {
        let dir = File::open(state)?;
        match dir.try_lock() {
            Ok(()) => Some(dir),
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::other("another rolling upgrade is active"))
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    } else {
        None
    };
    let project = Project::open(Path::new(&call.cwd))?;
    let spec = load_spec(&project, spec)?;
    let history = Journal::read(state, &spec.name)?;
    if history.rollout.is_none() && history.last.is_some() {
        return Err(invalid("this upgrade journal has no complete rollout plan; inspect it with status and verify the files before using a new name"));
    }
    let resume = if verb == "resume" {
        if !history.unfinished() {
            return Err(invalid("there is no unfinished upgrade to resume"));
        }
        Some(&history)
    } else {
        if history.unfinished() {
            return Err(invalid(
                "this upgrade is unfinished; use runs-upgrade resume with the original spec",
            ));
        }
        None
    };
    let plan = Plan::build(&project, spec, host, resume)?;
    match action {
        Action::Plan => {
            print_plan(&plan, emit);
            Ok((0, plan.preview()))
        }
        Action::Request => {
            let gate = Gate {
                host,
                adapter: NAME,
                actor: &call.actor,
                dry_run: call.dry_run,
            };
            let approval = gate.request(&plan.approval, "Approve the rolling replacement of the listed files and restart of the opted-in apps.")?;
            let id = approval["id"]
                .as_str()
                .expect("Gate validates the approval ID");
            print_plan(&plan, emit);
            let approve_command = format!("oxidepm approvals approve {id}");
            emit(OutputStream::Stdout, &format!("Approval ID: {id}"));
            emit(OutputStream::Stdout, &approve_command);
            let mut preview = plan.preview();
            preview["approval_id"] = json!(id);
            preview["approve_command"] = json!(approve_command);
            Ok((0, preview))
        }
        Action::Apply(id) => {
            let gate = Gate {
                host,
                adapter: NAME,
                actor: &call.actor,
                dry_run: call.dry_run,
            };
            let engine = Engine {
                host,
                project: &project,
                plan: &plan,
                deadline,
            };
            check_stop()?;
            let approval = gate.consume(&plan.approval, id)?;
            engine.run(state, &approval, emit)
        }
    }
}

fn print_plan(plan: &Plan, emit: &mut Emit<'_>) {
    emit(OutputStream::Stdout, &plan.approval.subject);
    emit(
        OutputStream::Stdout,
        &format!(
            "Plan only. Gate timeout {}s. Stability window {}s. Stops at the first failure.",
            plan.gate_secs, plan.stable_secs
        ),
    );
    for (index, item) in plan.instances.iter().enumerate() {
        let gate = item.gate.label();
        let action = match plan.continuation.get(index).map(|step| step.next) {
            Some(recovery::Next::Done) => "already complete",
            Some(recovery::Next::InstallStaged) => "install staged file",
            Some(recovery::Next::Gate) => "check installed file",
            Some(recovery::Next::RollBack) => "finish rollback",
            _ if item.skipped => "skipped",
            _ => "replace",
        };
        emit(
            OutputStream::Stdout,
            &format!(
                "{}: {action} {:?} from {:?} (old SHA-256 {}, gate: {gate})",
                item.app, item.target, item.artifact, item.old_sha256
            ),
        );
    }
    emit(
        OutputStream::Stdout,
        &format!("Plan digest: {}", plan.approval.digest()),
    );
}

fn check_stop() -> io::Result<()> {
    if STOPPING.load(Ordering::Relaxed) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "upgrade interrupted",
        ))
    } else {
        Ok(())
    }
}

fn usage(message: &str, emit: &mut Emit<'_>) -> io::Result<(i32, Value)> {
    emit(OutputStream::Stderr, message);
    Ok((2, json!({"error": message})))
}
