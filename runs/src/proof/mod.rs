//! Run commands and evaluate their proof markers.

mod ack;
mod evaluate;
mod local;
mod spec;

pub use evaluate::{evaluate, Failure, ProofResult, RowLog, RowResult};
pub use spec::Spec;

use std::io;
use std::path::Path;

use oxidepm_adapter_proto::messages::InvokeParams;
use oxidepm_adapter_runs_kit::approval::HostCall;
use serde_json::json;

use crate::verbs::{usage, Reply};

const USAGE: &str =
    "usage: runs-proof run SPEC | show RUN_ID | ack RUN_ID [--note TEXT] [--approval ID]";

pub(crate) fn invoke(
    state: &Path,
    call: &InvokeParams,
    host: Option<&dyn HostCall>,
) -> io::Result<Reply> {
    let [sub, path, args @ ..] = call.argv.as_slice() else {
        return Err(usage(USAGE));
    };
    match sub.as_str() {
        "show" if args.is_empty() => return ack::show(state, host, path),
        "ack" => return ack::ack(state, call, host, path, args),
        "run" if args.is_empty() => {}
        _ => return Err(usage(USAGE)),
    }
    let cwd = Path::new(&call.cwd);
    if !call.dry_run {
        return local::run(state, cwd, path);
    }
    let spec = Spec::load(path, cwd)?;
    let rows: Vec<_> = spec.runs.iter().map(|row| {
        json!({
            "id": row.id,
            "profile": row.profile,
            "program": row.argv[0].to_string_lossy(),
            "dir": crate::summary::clean_text(&row.dir.to_string_lossy()),
            "timeout_secs": row.timeout_secs,
            "expects": row.expects.iter().map(|&index| spec.expects[index].id.as_str()).collect::<Vec<_>>(),
        })
    }).collect();
    Ok(Reply {
        text: format!(
            "dry run: would run {} proof rows for {}\n",
            rows.len(),
            spec.name
        ),
        exit_code: 0,
        data: json!({"dry_run": true, "name": spec.name, "source": spec.source, "tree": spec.tree, "rows": rows}),
    })
}
