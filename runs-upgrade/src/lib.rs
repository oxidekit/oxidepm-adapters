//! Plan and perform approved rolling upgrades.

mod engine;
mod health;
mod journal;
mod plan;
mod project;
pub mod spec;
mod swap;

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs::{caps::MAX_WALL_SECS, record::State, skeleton::valid_campaign};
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
const USAGE: &str = "Usage: oxidepm [--dry-run] runs-upgrade rolling SPEC [--request | --approval ID]\n       oxidepm runs-upgrade status NAME";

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
    let (spec, action) = match args.as_slice() {
        ["rolling", spec] => (*spec, Action::Plan),
        ["rolling", spec, "--request"] => (*spec, Action::Request),
        ["rolling", spec, "--approval", id] => (*spec, Action::Apply(id)),
        ["status", name] => return Ok((0, status(state, name, emit)?)),
        [] | ["--help" | "-h"] => {
            emit(OutputStream::Stdout, USAGE);
            return Ok((0, json!({"usage": USAGE})));
        }
        _ => return Err(invalid(USAGE)),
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
    let plan = Plan::build(&project, load_spec(&project, spec)?, host)?;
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
            let approval = gate.consume(&plan.approval, id)?;
            let (state, result) = engine.run_from(0, state, &approval, emit)?;
            Ok((i32::from(state != State::Passed), result))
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
    for item in &plan.instances {
        let gate = item.gate.label();
        let action = if item.skipped { "skipped" } else { "replace" };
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

fn status(state: &Path, name: &str, emit: &mut Emit<'_>) -> io::Result<Value> {
    if !valid_campaign(name) {
        return Err(invalid("invalid upgrade name"));
    }
    let path = Journal::path(state, name);
    let latest = Journal::latest(state, name)?;
    emit(
        OutputStream::Stdout,
        &format!("Journal: {}", path.display()),
    );
    match &latest {
        Some(event) => emit(OutputStream::Stdout, &event.to_string()),
        None => emit(OutputStream::Stdout, "No complete journal entries."),
    }
    Ok(json!({"name": name, "journal": path, "last": latest}))
}
