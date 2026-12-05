mod site;
mod spec;

use std::io;
use std::path::Path;

use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult, OutputStream};
use serde_json::json;

use crate::legacy::service::{answer, Emit};
use crate::remote::invalid;

use self::site::Site;
use self::spec::Spec;

pub fn run(state: &Path, call: &InvokeParams, emit: &mut Emit<'_>) -> io::Result<InvokeResult> {
    let (path, action) = match call.argv.as_slice() {
        [path] => (path, Action::Plan),
        [path, flag] if flag == "--request" => (path, Action::Request),
        [path, flag, _] if flag == "--approval" => (path, Action::Apply),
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

    match action {
        Action::Plan => {
            let info = json!({"spec": spec, "tree_hash": tree, "site": site, "dry_run": true});
            emit(OutputStream::Stdout, &info.to_string());
            Ok(answer(0, info))
        }
        Action::Request | Action::Apply => Err(io::Error::other("Approval is unavailable")),
    }
}

enum Action {
    Plan,
    Request,
    Apply,
}
