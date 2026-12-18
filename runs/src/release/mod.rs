//! Check and report on a local release candidate.

mod artifacts;
mod checks;
mod evidence;
mod git;
mod paths;
mod report;
mod scan;
mod spec;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Instant;

use oxidepm_time::Date;
use oxidepm_adapter_proto::messages::InvokeParams;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::caps::Caps;
use crate::exec;
use crate::record::{new_run_id, scope_hash, Identity, Store};
use crate::verbs::{usage, Reply};
use crate::STOPPING;
use git::Git;
use spec::Spec;

const VERB: &str = "runs-release";
// Leave time for the report before the relay deadline.
const WALL_SECS: u64 = 880;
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

impl CheckId {
    fn as_str(self) -> &'static str {
        match self {
            Self::CleanTree => "clean_tree",
            Self::Branch => "branch",
            Self::Version => "version",
            Self::Changelog => "changelog",
            Self::Tests => "tests",
            Self::FreshClone => "fresh_clone",
            Self::Scan => "scan",
            Self::Artifacts => "artifacts",
        }
    }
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
    let started = Instant::now();
    let state = state.canonicalize()?;
    let store = Store::open(&state)?;
    let home = tempfile::tempdir_in(store.dir())?;
    let program = resolve_git(cwd).ok();
    let repo = spec.repo.path();
    let directory = spec.repo.directory()?;
    let git = Git {
        program: program.as_deref(),
        repo: &repo,
        directory: &directory,
        home: home.path(),
        started,
    };
    let snapshot = git.snapshot().ok();
    let tree = snapshot
        .as_ref()
        .and_then(|snapshot| git.entries(&snapshot.tree).ok());
    let (scan_check, scan) = scan::check(&git, &spec.scan, tree.as_ref());
    let (artifact_check, artifacts) = artifacts::check(spec.artifacts.as_ref(), started);
    let mut checks = checks::repository(spec, &git, snapshot.as_ref(), tree.as_ref());
    checks.extend([scan_check, artifact_check]);
    let today = Date::today_utc();
    for check in &mut checks {
        if let Some(known) = spec.known_red.get(&check.id) {
            check.annotate(known, today);
        }
    }
    let identity = Identity {
        run_id: new_run_id(),
        verb: VERB.into(),
        campaign: spec.name.clone(),
        scope_hash: scope_hash(VERB, &spec.name, &repo, std::slice::from_ref(&spec.digest)),
        source_id: snapshot
            .as_ref()
            .map(|snapshot| snapshot.commit.as_str().into()),
        tree_hash: snapshot
            .as_ref()
            .map(|snapshot| snapshot.tree.as_str().into()),
        caps: Caps::new(Some(WALL_SECS), None).map_err(io::Error::other)?,
    };
    report::Report::new(&identity, checks, scan, artifacts).save(&state, &store, &identity)
}

fn check_time(started: Instant) -> io::Result<()> {
    if STOPPING.load(Ordering::Relaxed) || started.elapsed().as_secs() >= WALL_SECS {
        return Err(io::Error::other(
            "preflight stopped or reached its time limit",
        ));
    }
    Ok(())
}
