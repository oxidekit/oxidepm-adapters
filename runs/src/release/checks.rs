use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use serde::Serialize;

use super::evidence::{self, Problem};
use super::git::{Git, Kind, Snapshot, Tree};
use super::paths::Location;
use super::{CheckId, Spec};

const MAX_METADATA_FILE: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub(super) enum Status {
    Pass,
    Fail,
    Skip,
}

#[derive(Serialize)]
pub(super) struct Check {
    pub id: CheckId,
    pub status: Status,
    pub code: &'static str,
    pub reason: &'static str,
}

impl Check {
    pub fn pass(id: CheckId, reason: &'static str) -> Self {
        Self {
            id,
            status: Status::Pass,
            code: "ok",
            reason,
        }
    }

    pub fn fail(id: CheckId, code: &'static str, reason: &'static str) -> Self {
        Self {
            id,
            status: Status::Fail,
            code,
            reason,
        }
    }

    pub fn skip(id: CheckId, reason: &'static str) -> Self {
        Self {
            id,
            status: Status::Skip,
            code: "not_requested",
            reason,
        }
    }
}

pub(super) fn repository(
    spec: &Spec,
    git: &Git<'_>,
    repo: &Path,
    snapshot: Option<&Snapshot>,
    tree: Option<&Tree>,
) -> Vec<Check> {
    let clean = snapshot.map(|snapshot| git.clean(repo, &snapshot.commit));
    let clean = match clean {
        Some(Ok(true)) => Check::pass(CheckId::CleanTree, "worktree and index are clean"),
        Some(Ok(false)) => Check::fail(
            CheckId::CleanTree,
            "dirty_tree",
            "worktree or index has changes or hidden paths",
        ),
        _ => Check::fail(
            CheckId::CleanTree,
            "git_status_failed",
            "could not establish repository status",
        ),
    };
    let branch = match spec.branch.as_deref() {
        None => Check::skip(CheckId::Branch, "no branch was requested"),
        Some(expected) => match git.branch_matches(repo, expected) {
            Ok(true) => Check::pass(CheckId::Branch, "current branch matches"),
            Ok(false) => Check::fail(
                CheckId::Branch,
                "branch_mismatch",
                "current branch differs from the expected branch",
            ),
            Err(_) => Check::fail(
                CheckId::Branch,
                "branch_unavailable",
                "could not read the current branch",
            ),
        },
    };
    let (version, changelog) = version_and_changelog(spec, git, repo, tree);
    vec![
        clean,
        branch,
        version,
        changelog,
        test_summaries(spec, snapshot),
        fresh_summary(spec, snapshot),
    ]
}

fn version_and_changelog(
    spec: &Spec,
    git: &Git<'_>,
    repo: &Path,
    tree: Option<&Tree>,
) -> (Check, Check) {
    let read_tracked = |file| {
        tree.ok_or_else(|| io::Error::other("Git tree is unavailable"))
            .and_then(|tree| text_at_head(git, repo, tree, file))
    };
    let text = read_tracked(&spec.version.file);
    let version = text
        .as_ref()
        .ok()
        .and_then(|text| captured_version(spec, text));
    let version_check = if text.is_err() {
        Check::fail(
            CheckId::Version,
            "version_unavailable",
            "could not read the version file at HEAD",
        )
    } else if version.is_some() {
        Check::pass(CheckId::Version, "version pattern matched once")
    } else {
        Check::fail(
            CheckId::Version,
            "version_mismatch",
            "version pattern did not identify one version",
        )
    };
    let changelog = match (&spec.changelog, version) {
        (None, _) => Check::skip(CheckId::Changelog, "no changelog was requested"),
        (Some(_), None) => Check::fail(
            CheckId::Changelog,
            "version_unavailable",
            "a version is required to check the changelog",
        ),
        (Some(changelog), Some(version)) => match read_tracked(&changelog.file) {
            Ok(text) => {
                let expected = changelog.template.replace("{version}", version);
                if text.lines().any(|line| line.trim() == expected.trim()) {
                    Check::pass(CheckId::Changelog, "changelog names the version")
                } else {
                    Check::fail(
                        CheckId::Changelog,
                        "changelog_mismatch",
                        "changelog is missing the version line",
                    )
                }
            }
            Err(_) => Check::fail(
                CheckId::Changelog,
                "changelog_unavailable",
                "could not read the changelog at HEAD",
            ),
        },
    };
    (version_check, changelog)
}

fn text_at_head(git: &Git<'_>, repo: &Path, tree: &Tree, file: &Location) -> io::Result<String> {
    let entry = tree
        .get(file.relative.as_os_str().as_bytes())
        .filter(|entry| entry.kind == Kind::File && entry.size <= MAX_METADATA_FILE)
        .ok_or_else(|| io::Error::other("no bounded regular file at HEAD"))?;
    let text = String::from_utf8(git.blob(repo, entry)?).map_err(io::Error::other)?;
    if text.contains('\0') {
        return Err(io::Error::other("file at HEAD is binary"));
    }
    Ok(text)
}

fn captured_version<'a>(spec: &Spec, text: &'a str) -> Option<&'a str> {
    let mut matches = text
        .lines()
        .flat_map(|line| spec.version.pattern.captures_iter(line));
    let version = matches.next()?.get(1)?.as_str();
    (matches.next().is_none()
        && !version.trim().is_empty()
        && version.len() <= 128
        && !version.chars().any(char::is_control))
    .then_some(version)
}

fn test_summaries(spec: &Spec, snapshot: Option<&Snapshot>) -> Check {
    let id = CheckId::Tests;
    if spec.tests.is_empty() {
        return Check::fail(id, "no_test_evidence", "no test summaries were supplied");
    }
    let Some(snapshot) = snapshot else {
        return Check::fail(
            id,
            "repository_unavailable",
            "could not identify HEAD and its tree",
        );
    };
    let mut failed = false;
    for file in &spec.tests {
        match evidence::verify(file, snapshot, false) {
            Ok(()) => {}
            Err(Problem::Failed) => failed = true,
            Err(problem) => return Check::fail(id, problem.code(), problem.reason()),
        }
    }
    if failed {
        return Check::fail(id, Problem::Failed.code(), Problem::Failed.reason());
    }
    Check::pass(id, "all test summaries passed for HEAD and its tree")
}

fn fresh_summary(spec: &Spec, snapshot: Option<&Snapshot>) -> Check {
    let id = CheckId::FreshClone;
    let Some(snapshot) = snapshot else {
        return Check::fail(
            id,
            "repository_unavailable",
            "could not identify HEAD and its tree",
        );
    };
    match evidence::verify(&spec.fresh, snapshot, true) {
        Ok(()) => Check::pass(id, "fresh clone passed for HEAD and its tree"),
        Err(problem) => Check::fail(id, problem.code(), problem.reason()),
    }
}
