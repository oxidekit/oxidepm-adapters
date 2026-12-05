mod execute;
mod live;
mod plan;
pub(crate) mod process;
mod site;
mod spec;

use std::io;
use std::path::Path;

use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_proto::Limits;
use oxidepm_adapter_runs_kit::approval::{Gate, HostCall};
use serde_json::json;

use crate::legacy::service::{answer, Emit};
use crate::legacy::shell::shell_quote;
use crate::remote::{invalid, NAME};
use crate::SshRunner;

use self::execute::Publish;
use self::plan::Prepared;
use self::process::PublishRunner;
use self::site::Site;
use self::spec::Spec;

pub fn run(
    ssh: &impl SshRunner,
    tools: &impl PublishRunner,
    host: &dyn HostCall,
    state: &Path,
    call: &InvokeParams,
    emit: &mut Emit<'_>,
) -> io::Result<InvokeResult> {
    let (path, action) = match call.argv.as_slice() {
        [path] => (path, Action::Plan),
        [path, flag] if flag == "--request" => (path, Action::Request),
        [path, flag, id] if flag == "--approval" => (path, Action::Apply(id)),
        _ => {
            return Err(invalid(
                "Expected docs-publish SPEC [--request | --approval ID]",
            ))
        }
    };
    if call.dry_run && !matches!(action, Action::Plan) {
        return Err(invalid("approval commands require a live invocation"));
    }
    let cwd = Path::new(&call.cwd).canonicalize()?;
    let spec = Spec::load(&cwd, path)?;
    let tree = spec.check_gates(&cwd, state)?;
    let site = Site::read(&cwd, &spec.site_dir)?;
    let prepared = Prepared::new(&spec, &site, &tree)?;
    let gate = Gate {
        host,
        adapter: NAME,
        actor: &call.actor,
        dry_run: call.dry_run,
    };

    match action {
        Action::Plan => {
            prepared.print(emit);
            Ok(answer(0, prepared.fields(true)))
        }
        Action::Request => request(&gate, path, &prepared, emit),
        Action::Apply(id) => Publish {
            ssh,
            tools,
            spec: &spec,
            source: &site,
            cwd: &cwd,
            prepared: &prepared,
        }
        .apply(&gate, id, state, emit),
    }
}

fn request(
    gate: &Gate<'_>,
    path: &str,
    prepared: &Prepared<'_>,
    emit: &mut Emit<'_>,
) -> io::Result<InvokeResult> {
    let command = format!(
        "oxidepm runs-remote docs-publish {} --approval ",
        shell_quote(path)
    );
    if command.len() + 36 > Limits::PROTOCOL_1.invoke_output_frame {
        return Err(invalid("The approval command is too long to print"));
    }
    let approval = gate.request(
        &prepared.plan,
        "Publish the built documentation site and check it live",
    )?;
    let id = approval["id"]
        .as_str()
        .expect("approval ID checked by the gate");
    let approve_command = format!("oxidepm approvals approve {id}");
    let publish_command = format!("{command}{id}");
    let mut fields = prepared.fields(false);
    fields["approval_id"] = json!(id);
    fields["approve_command"] = json!(approve_command);
    fields["publish_command"] = json!(publish_command);
    prepared.print(emit);
    emit(OutputStream::Stdout, &format!("Approval ID: {id}"));
    emit(OutputStream::Stdout, &approve_command);
    emit(OutputStream::Stdout, &publish_command);
    Ok(answer(0, fields))
}

enum Action<'a> {
    Plan,
    Request,
    Apply(&'a str),
}
