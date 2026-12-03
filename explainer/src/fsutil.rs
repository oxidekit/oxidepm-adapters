//! Small helpers for the owner-only state files this crate writes.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use rustix::fs::OFlags;

use crate::model::Error;

/// Create the state directory owner-only when it does not exist yet.
pub(crate) fn ensure_dir(dir: &Path) -> Result<(), Error> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Read a regular file (never through a link), at most `cap` bytes. `None` when absent.
pub(crate) fn read_capped(path: &Path, cap: u64) -> Result<Option<Vec<u8>>, Error> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(Error::Invalid(
            "state file is not a regular file".to_owned(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(Error::Invalid("state file is over its size cap".to_owned()));
    }
    Ok(Some(bytes))
}

/// Replace a file atomically with owner-only access.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let staging = path.with_file_name(format!("{name}.new"));
    let _ = fs::remove_file(&staging);
    let mut file: File = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staging)?;
    file.write_all(bytes)?;
    file.sync_data()?;
    fs::rename(&staging, path)?;
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// An advisory lock on a file in the state directory, released on drop.
pub(crate) struct Lock {
    _file: File,
}

impl Lock {
    pub(crate) fn exclusive(path: &Path) -> Result<Self, Error> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(path)?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
            .map_err(|err| Error::Io(err.into()))?;
        Ok(Self { _file: file })
    }

    pub(crate) fn shared_existing(path: &Path) -> Result<Option<Self>, Error> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        if !file.metadata()?.is_file() {
            return Err(crate::model::invalid(
                "bundle manifest lock is not a regular file",
            ));
        }
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockShared)
            .map_err(|err| Error::Io(err.into()))?;
        Ok(Some(Self { _file: file }))
    }
}
