use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rustix::fs::{self as at, AtFlags, Mode, OFlags, RenameFlags};

use crate::plan::{Instance, Plan};
use crate::project::{file_key, regular, sha256, Entry, Project};

pub(crate) struct Swapped {
    entry: Entry,
    previous: OsString,
    old_key: (u64, u64),
    new_key: (u64, u64),
    new_sha256: String,
}

#[derive(Debug)]
pub(crate) struct SwapFailure {
    pub error: io::Error,
    pub recovery_needed: bool,
}

impl From<io::Error> for SwapFailure {
    fn from(error: io::Error) -> Self {
        Self {
            error,
            recovery_needed: false,
        }
    }
}

pub(crate) fn previous_path(plan: &Plan, instance: &Instance) -> PathBuf {
    sibling_path(&instance.target, ".prev-", &plan.name)
}

pub(crate) fn sibling_path(target: &Path, suffix: &str, name: &str) -> PathBuf {
    let mut path = target.as_os_str().to_os_string();
    path.push(suffix);
    path.push(name);
    path.into()
}

pub(crate) fn swap(
    project: &Project,
    plan: &Plan,
    instance: &Instance,
    deadline: Instant,
) -> Result<Swapped, SwapFailure> {
    let entry = project.entry(&instance.target)?;
    let previous = entry.sibling(".prev-", &plan.name);
    let staged = entry.sibling(".new-", &plan.name);
    entry.require_missing(&previous, &plan.name)?;
    entry.require_missing(&staged, &plan.name)?;

    let mut old = entry.open()?;
    let old_key = file_key(&old)?;
    let mut source = project.entry(&instance.artifact)?.open()?;
    let mut copy = File::from(
        at::openat(
            &entry.dir,
            &staged,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?,
    );
    let new_key = file_key(&copy)?;
    let result = (|| -> Result<(), SwapFailure> {
        io::copy(&mut source, &mut copy)?;
        copy.seek(SeekFrom::Start(0))?;
        if sha256(&mut copy)? != plan.new_sha256 {
            return Err(io::Error::other("staged artifact SHA-256 changed after preflight").into());
        }
        let mode = old.metadata()?.permissions().mode() & 0o775;
        at::fchmod(&copy, Mode::from_bits_truncate(mode)).map_err(io::Error::from)?;
        copy.sync_all()?;
        if sha256(&mut old)? != instance.old_sha256 {
            return Err(io::Error::other("target SHA-256 changed after preflight").into());
        }
        if file_key(&entry.open()?)? != old_key {
            return Err(io::Error::other("target was replaced after preflight").into());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("insufficient time left to restart and roll back").into());
        }
        rename_new(&entry, &entry.name, &previous)?;
        // Check the file identity here so the target is absent only during the rename pair.
        let installed = (|| -> io::Result<()> {
            if file_key(&regular(&entry.dir, &previous)?)? != old_key {
                return Err(io::Error::other("target changed during the swap"));
            }
            if file_key(&regular(&entry.dir, &staged)?)? != new_key {
                return Err(io::Error::other(
                    "staged artifact was replaced during the swap",
                ));
            }
            rename_new(&entry, &staged, &entry.name)
        })();
        if let Err(error) = installed {
            return Err(recover_swap(
                error,
                rename_new(&entry, &previous, &entry.name).and_then(|()| entry.dir.sync_all()),
            ));
        }
        if let Err(error) = entry.dir.sync_all() {
            return Err(recover_swap(
                error,
                at::renameat(&entry.dir, &previous, &entry.dir, &entry.name)
                    .map_err(io::Error::from)
                    .and_then(|()| entry.dir.sync_all()),
            ));
        }
        Ok(())
    })();

    if result.is_err()
        && at::statat(&entry.dir, &staged, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|stat| (stat.st_dev, stat.st_ino) == new_key)
    {
        // Remove only the staging file created by this invocation.
        let _ = at::unlinkat(&entry.dir, &staged, AtFlags::empty());
    }
    result?;
    Ok(Swapped {
        entry,
        previous,
        old_key,
        new_key,
        new_sha256: plan.new_sha256.clone(),
    })
}

pub(crate) fn discard_stage(
    project: &Project,
    plan: &Plan,
    instance: &Instance,
    digest: &str,
) -> io::Result<()> {
    let entry = project.entry(&instance.target)?;
    let staged = entry.sibling(".new-", &plan.name);
    let previous = entry.sibling(".prev-", &plan.name);
    entry.require_missing(&previous, &plan.name)?;
    verified_key(&entry, &entry.name, &instance.old_sha256)?;
    let key = verified_key(&entry, &staged, digest)?;
    if file_key(&regular(&entry.dir, &staged)?)? != key {
        return Err(io::Error::other("staging file changed before cleanup"));
    }
    at::unlinkat(&entry.dir, &staged, AtFlags::empty())?;
    entry.dir.sync_all()
}

pub(crate) fn recover(
    project: &Project,
    plan: &Plan,
    instance: &Instance,
    install_staged: bool,
) -> io::Result<Swapped> {
    let entry = project.entry(&instance.target)?;
    let previous = entry.sibling(".prev-", &plan.name);
    let staged = entry.sibling(".new-", &plan.name);
    let old_key = verified_key(&entry, &previous, &instance.old_sha256)?;
    let new_key = if install_staged {
        let key = verified_key(&entry, &staged, &plan.new_sha256)?;
        rename_new(&entry, &staged, &entry.name)?;
        entry.dir.sync_all()?;
        key
    } else {
        entry.require_missing(&staged, &plan.name)?;
        verified_key(&entry, &entry.name, &plan.new_sha256)?
    };
    Ok(Swapped {
        entry,
        previous,
        old_key,
        new_key,
        new_sha256: plan.new_sha256.clone(),
    })
}

fn verified_key(entry: &Entry, name: &OsString, digest: &str) -> io::Result<(u64, u64)> {
    let mut file = regular(&entry.dir, name)?;
    if sha256(&mut file)? != digest {
        return Err(io::Error::other(format!(
            "{name:?} changed since preflight"
        )));
    }
    let key = file_key(&file)?;
    if file_key(&regular(&entry.dir, name)?)? != key {
        return Err(io::Error::other(format!(
            "{name:?} was replaced during verification"
        )));
    }
    Ok(key)
}

impl Swapped {
    pub fn restore(&self, instance: &Instance) -> io::Result<()> {
        let mut old = regular(&self.entry.dir, &self.previous)?;
        if file_key(&old)? != self.old_key || sha256(&mut old)? != instance.old_sha256 {
            return Err(io::Error::other("previous file changed before rollback"));
        }
        if verified_key(&self.entry, &self.entry.name, &self.new_sha256)? != self.new_key {
            return Err(io::Error::other("replacement file changed before rollback"));
        }
        at::renameat(
            &self.entry.dir,
            &self.previous,
            &self.entry.dir,
            &self.entry.name,
        )?;
        self.entry.dir.sync_all()
    }
}

fn recover_swap(error: io::Error, restored: io::Result<()>) -> SwapFailure {
    match restored {
        Ok(()) => error.into(),
        Err(restore_error) => SwapFailure {
            error: io::Error::other(format!(
                "{error}; restoring the previous file failed: {restore_error}"
            )),
            recovery_needed: true,
        },
    }
}

fn rename_new(entry: &Entry, from: &OsString, to: &OsString) -> io::Result<()> {
    at::renameat_with(&entry.dir, from, &entry.dir, to, RenameFlags::NOREPLACE)
        .map_err(io::Error::from)
}
