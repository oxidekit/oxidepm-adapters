//! Check and report on a local release candidate.

mod checks;
mod evidence;
mod git;
mod paths;
mod spec;

use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use oxidepm_adapter_proto::messages::InvokeParams;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::exec;
use crate::verbs::{usage, Reply};
use checks::{Check, Status};
use git::Git;
use spec::Spec;

const VERB: &str = "runs-release";
const WALL_SECS: u64 = 900;
const USAGE: &str = "usage: runs-release preflight SPEC";
const NOTICE: &str = "This check only reports. It does not tag, pu\
sh, sign or upload.\n";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckId {
    CleanTree,
    Branch,
    Version,
    Changelog,
    Tests,
    FreshClone,
    Scan,
    Artifacts,
}

const CHECKS: [CheckId; 8] = [
    CheckId::CleanTree,
    CheckId::Branch,
    CheckId::Version,
    CheckId::Changelog,
    CheckId::Tests,
    CheckId::FreshClone,
    CheckId::Scan,
    CheckId::Artifacts,
];

pub(crate) fn invoke(state: &Path, call: &InvokeParams) -> io::Result<Reply> {
    let [sub, path] = call.argv.as_slice() else {
        return Err(usage(USAGE));
    };
    if sub != "preflight" {
        return Err(usage(USAGE));
    }
    let cwd = Path::new(&call.cwd);
    let spec = Spec::load(path, cwd, state)?;
    if !call.dry_run {
        return check_local(state, cwd, &spec);
    }
    resolve_git(cwd)?;
    let patterns = spec
        .scan
        .patterns
        .as_ref()
        .map_err(|error| usage(error.code()))?;
    if spec.tests.is_empty() {
        return Err(usage("declare at least one test summary"));
    }
    Ok(Reply {
        exit_code: 0,
        text: format!(
            "dry run: {VERB} would check {} and save a private report\n\
             clean tree, branch, version, changelog, tests, fresh clone, scan, artifacts\n{NOTICE}",
            spec.name,
        ),
        data: json!({
            "dry_run": true,
            "name": spec.name,
            "spec_sha256": spec.digest,
            "repo": spec.repo.path(),
            "checks": CHECKS,
            "version_file": spec.version.file.relative,
            "version_capture_groups": spec.version.pattern.captures_len() - 1,
            "changelog_file": spec.changelog.as_ref().map(|change| &change.file.relative),
            "changelog_check": spec.changelog.as_ref().is_some_and(|change| !change.template.is_empty()),
            "expected_branch": spec.branch,
            "test_summaries": spec.tests.len(),
            "fresh_summary": spec.fresh.relative,
            "scan_patterns": patterns.len(),
            "since_tag": spec.scan.since_tag,
            "artifacts_dir": spec.artifacts.as_ref().map(|item| &item.dir.relative),
            "max_artifact_bytes": spec.artifacts.as_ref().map(|item| item.max_bytes),
            "known_red": spec.known_red.keys().collect::<Vec<_>>(),
        }),
    })
}

fn resolve_git(cwd: &Path) -> io::Result<PathBuf> {
    let error = || usage("git is required at /usr/bin/git or /usr/local/bin/git in the sandbox");
    let git = exec::resolve("git", cwd).map_err(|_| error())?;
    match git.to_str() {
        Some("/usr/bin/git" | "/usr/local/bin/git") => Ok(git),
        _ => Err(error()),
    }
}

fn check_local(state: &Path, cwd: &Path, spec: &Spec) -> io::Result<Reply> {
    let home = tempfile::tempdir_in(state)?;
    let program = resolve_git(cwd)?;
    let git = Git {
        program: &program,
        home: home.path(),
        started: Instant::now(),
    };
    let repo = spec.repo.path().canonicalize()?;
    let snapshot = git.snapshot(&repo).ok();
    let tree = snapshot
        .as_ref()
        .and_then(|snapshot| git.entries(&repo, &snapshot.tree).ok());
    let mut checks = checks::repository(spec, &git, &repo, snapshot.as_ref(), tree.as_ref());
    checks.push(Check::fail(
        CheckId::Scan,
        "scan_incomplete",
        "the mandatory scan did not run",
    ));
    checks.push(Check::skip(
        CheckId::Artifacts,
        "artifacts were not checked",
    ));
    let ready = checks.iter().all(|check| check.status != Status::Fail);
    Ok(Reply {
        exit_code: i32::from(!ready),
        text: format!("NOT READY\n{NOTICE}"),
        data: json!({"checks": checks, "readiness": "NOT READY", "verdict": "FAIL"}),
    })
}
