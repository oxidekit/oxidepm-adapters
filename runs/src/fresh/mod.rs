//! Check a local repository in a private fresh clone.

mod git;
mod local;
mod scan;
mod spec;

use std::io;
use std::path::Path;

use oxidepm_adapter_proto::messages::InvokeParams;
use serde_json::json;

use crate::exec;
use crate::verbs::{exec_option, usage, Reply};
use spec::Spec;

const USAGE: &str = "usage: runs-fresh clone SPEC [--commit SHA] [--keep]";

pub(crate) fn invoke(state: &Path, call: &InvokeParams) -> io::Result<Reply> {
    let [sub, path, args @ ..] = call.argv.as_slice() else {
        return Err(usage(USAGE));
    };
    if sub != "clone" {
        return Err(usage(USAGE));
    }
    let cwd = Path::new(&call.cwd);
    let mut args = args.to_vec();
    let keep = if let Some(index) = args.iter().position(|arg| arg == "--keep") {
        args.remove(index);
        true
    } else {
        false
    };
    let commit = exec_option(&mut args, "--commit")?;
    if !args.is_empty() {
        return Err(usage(USAGE));
    }
    let spec = Spec::load(path, cwd, commit)?;
    let git = exec::resolve("git", cwd).map_err(|_| {
        usage("git is required at /usr/bin/git or /usr/local/bin/git in the sandbox")
    })?;
    if !matches!(git.to_str(), Some("/usr/bin/git" | "/usr/local/bin/git")) {
        return Err(usage(
            "git is required at /usr/bin/git or /usr/local/bin/git in the sandbox",
        ));
    }
    if !call.dry_run {
        return local::run(state, cwd, spec, &git, keep);
    }
    let steps: Vec<_> = spec.steps.iter().map(|step| {
        json!({"id": step.judge.id, "program": step.argv[0], "dir": step.dir, "timeout_secs": step.timeout_secs})
    }).collect();
    Ok(Reply {
        exit_code: 0,
        text: format!(
            "dry run: would clone {} and run {} smoke steps\n",
            spec.name,
            steps.len()
        ),
        data: json!({
            "dry_run": true,
            "name": spec.name,
            "source": spec.source.to_string_lossy(),
            "commit": spec.commit.as_deref().unwrap_or("HEAD"),
            "steps": steps,
            "scan_patterns": spec.scan.as_ref().map(Vec::len),
            "keep": keep,
        }),
    })
}
