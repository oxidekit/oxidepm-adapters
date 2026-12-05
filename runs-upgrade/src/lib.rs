//! Plan and perform approved rolling upgrades.

mod health;
mod plan;
mod project;
pub mod spec;

use std::io;
use std::path::Path;

use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs_kit::{
    actor::require_human,
    approval::{Gate, HostCall},
};
use serde_json::{json, Value};

use crate::plan::{GateMode, Plan};
use crate::project::{load_spec, Project};
use crate::spec::invalid;

pub const NAME: &str = "runs-upgrade";
const USAGE: &str = "Usage: oxidepm [--dry-run] runs-upgrade rolling SPEC [--request | --approval ID]\n       oxidepm runs-upgrade status NAME";

type Emit<'a> = dyn FnMut(OutputStream, &str) + 'a;

/// Run a relayed invocation from a blocking task on the adapter's runtime.
pub fn invoke(
    host: &dyn HostCall,
    _state: &Path,
    call: InvokeParams,
    emit: &mut Emit<'_>,
) -> InvokeResult {
    match dispatch(host, &call, emit) {
        Ok(result) => InvokeResult {
            exit_code: 0,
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

fn dispatch(host: &dyn HostCall, call: &InvokeParams, emit: &mut Emit<'_>) -> io::Result<Value> {
    require_human(&call.actor)
        .map_err(|message| io::Error::new(io::ErrorKind::PermissionDenied, message))?;
    let args: Vec<&str> = call.argv.iter().map(String::as_str).collect();
    let (spec, action) = match args.as_slice() {
        ["rolling", spec] => (*spec, Action::Plan),
        ["rolling", spec, "--request"] => (*spec, Action::Request),
        ["rolling", spec, "--approval", id] => (*spec, Action::Apply(id)),
        [] | ["--help" | "-h"] => {
            emit(OutputStream::Stdout, USAGE);
            return Ok(json!({"usage": USAGE}));
        }
        _ => return Err(invalid(USAGE)),
    };
    if call.dry_run && !matches!(action, Action::Plan) {
        return Err(invalid("approval commands require a live invocation"));
    }
    let project = Project::open(Path::new(&call.cwd))?;
    let plan = Plan::build(&project, load_spec(&project, spec)?, host)?;
    match action {
        Action::Plan => {
            print_plan(&plan, emit);
            Ok(plan.preview())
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
            Ok(preview)
        }
        Action::Apply(id) => Err(io::Error::other(format!(
            "approval {id:?} cannot be applied yet"
        ))),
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
        let gate = match item.gate {
            GateMode::Health => "health",
            GateMode::ProcessOnly => "process-only",
        };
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
