use std::ffi::OsStr;
use std::io;

use serde::Serialize;

use crate::journal::{EntryProgress, Phase};
use crate::plan::Instance;
use crate::project::{regular, sha256, Entry};
use crate::spec::invalid;
use crate::swap::sibling_path;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub(crate) struct Files {
    pub target: Option<String>,
    pub previous: Option<String>,
    pub staged: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Next {
    Start,
    InstallStaged,
    Gate,
    RollBack,
    Done,
}

impl Files {
    pub fn read(entry: &Entry, name: &str, phase: Phase) -> io::Result<Self> {
        let target = digest(entry, &entry.name)?;
        if matches!(phase, Phase::Passed | Phase::Skipped | Phase::RolledBack) {
            return Ok(Self {
                target,
                ..Self::default()
            });
        }
        Ok(Self {
            target,
            previous: digest(entry, &entry.sibling(".prev-", name))?,
            staged: digest(entry, &entry.sibling(".new-", name))?,
        })
    }

    pub fn next(
        &self,
        item: &Instance,
        entry: &EntryProgress,
        new: &str,
        name: &str,
    ) -> io::Result<Next> {
        use Phase::*;

        let old = Some(item.old_sha256.as_str());
        let target = self.target.as_deref();
        let previous = self.previous.as_deref();
        let staged = self.staged.as_deref();
        let next = match entry.phase {
            Passed | Skipped if target == Some(new) => Next::Done,
            Unstarted | Planned
                if target == old
                    && previous.is_none()
                    && (entry.phase == Planned || staged.is_none()) =>
            {
                Next::Start
            }
            Planned if target.is_none() && previous == old && staged == Some(new) => {
                Next::InstallStaged
            }
            Planned | Swapped | Restarting | Restarted
                if target == Some(new) && previous == old && staged.is_none() =>
            {
                Next::Gate
            }
            GateFailed if target == Some(new) && previous == old && staged.is_none() => {
                Next::RollBack
            }
            GateFailed | RollbackRestarting | RollbackRestarted
                if target == old && previous.is_none() && staged.is_none() =>
            {
                Next::RollBack
            }
            _ => {
                return Err(files_error(
                    item,
                    name,
                    "file hashes do not match the recorded upgrade state",
                ))
            }
        };
        Ok(next)
    }
}

pub(crate) fn files_error(
    item: &Instance,
    name: &str,
    reason: impl std::fmt::Display,
) -> io::Error {
    invalid(format!(
        "{reason}. Inspect {:?}, {:?}, and {:?}",
        item.target,
        sibling_path(&item.target, ".prev-", name),
        sibling_path(&item.target, ".new-", name),
    ))
}

fn digest(entry: &Entry, name: &OsStr) -> io::Result<Option<String>> {
    match regular(&entry.dir, name) {
        Ok(mut file) => sha256(&mut file).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
