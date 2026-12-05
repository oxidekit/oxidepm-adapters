use std::io;
use std::os::unix::ffi::OsStrExt;

use chrono::NaiveDate;
use serde::Serialize;

use super::evidence::{self, Problem};
use super::git::{Git, Kind, Snapshot, Tree};
use super::paths::Location;
use super::spec::KnownRed;
use super::{CheckId, Spec};

const MAX_METADATA_FILE: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) enum Status {
    #[serde(rename = "PASS")]
    Pass,
    #[serde(rename = "FAIL")]
    Fail,
    #[serde(rename = "SKIP")]
    Skip,
    #[serde(rename = "KNOWN-RED")]
    KnownRed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
            Self::KnownRed => "KNOWN-RED",
        }
    }
}

#[derive(Serialize)]
struct Waiver {
    #[serde(flatten)]
    entry: KnownRed,
    expired: bool,
    eligible: bool,
}

#[derive(Serialize)]
pub(super) struct Check {
    pub id: CheckId,
    pub status: Status,
    pub code: &'static str,
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    known_red: Option<Waiver>,
}

impl Check {
    pub fn pass(id: CheckId, reason: &'static str) -> Self {
        Self {
            id,
            status: Status::Pass,
            known_red: None,
            code: "ok",
            reason,
        }
    }

    pub fn fail(id: CheckId, code: &'static str, reason: &'static str) -> Self {
        Self {
            id,
            status: Status::Fail,
            known_red: None,
            code,
            reason,
        }
    }

    pub fn skip(id: CheckId, reason: &'static str) -> Self {
        Self {
            id,
            status: Status::Skip,
            known_red: None,
            code: "not_requested",
            reason,
        }
    }
    pub fn annotate(&mut self, known: &KnownRed, today: NaiveDate) {
        if self.status != Status::Fail {
            return;
        }
        let expired = known.expires < today;
        let eligible = matches!(
            (self.id, self.code),
            (CheckId::Branch, "branch_mismatch")
                | (CheckId::Version, "version_mismatch")
                | (CheckId::Changelog, "changelog_mismatch")
                | (CheckId::Tests, "failed_summary")
                | (CheckId::Artifacts, "artifact_too_large")
        );
        self.known_red = Some(Waiver {
            entry: known.clone(),
            expired,
            eligible,
        });
        if eligible && !expired {
            self.status = Status::KnownRed;
        }
    }

    pub fn note(&self) -> String {
        let Some(known) = &self.known_red else {
            return self.reason.into();
        };
        let qualifier = match (known.expired, known.eligible) {
            (true, _) => "expired ",
            (false, false) => "ineligible ",
            (false, true) => "",
        };
        format!(
            "{} ({qualifier}known red: {}, expires {})",
            self.reason, known.entry.reason, known.entry.expires
        )
    }
}

pub(super) fn repository(
    spec: &Spec,
    git: &Git<'_>,
    snapshot: Option<&Snapshot>,
    tree: Option<&Tree>,
) -> Vec<Check> {
    let status = snapshot.map(|snapshot| git.clean(&snapshot.commit));
    let mut clean = match status {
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
        Some(expected) => match git.branch_matches(expected) {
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
    let (version, changelog) = version_and_changelog(spec, git, tree);
    let tests = test_summaries(spec, snapshot);
    let fresh = fresh_summary(spec, snapshot);
    if snapshot.is_some_and(|original| !git.snapshot().is_ok_and(|current| current == *original)) {
        clean = Check::fail(
            CheckId::CleanTree,
            "repository_changed",
            "could not confirm the original HEAD and tree",
        );
    }
    vec![clean, branch, version, changelog, tests, fresh]
}

fn version_and_changelog(spec: &Spec, git: &Git<'_>, tree: Option<&Tree>) -> (Check, Check) {
    let read_tracked = |file| {
        tree.ok_or_else(|| io::Error::other("Git tree is unavailable"))
            .and_then(|tree| text_at_head(git, tree, file))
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

fn text_at_head(git: &Git<'_>, tree: &Tree, file: &Location) -> io::Result<String> {
    let entry = tree
        .get(file.relative.as_os_str().as_bytes())
        .filter(|entry| entry.kind == Kind::File && entry.size <= MAX_METADATA_FILE)
        .ok_or_else(|| io::Error::other("no bounded regular file at HEAD"))?;
    let text = String::from_utf8(git.blob(entry)?).map_err(io::Error::other)?;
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
