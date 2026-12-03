//! Private state files: directories and files only the adapter's user can reach.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Create (when missing) and check a private directory: not a link, no group or other access.
pub fn private_dir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                File::open(parent)?.sync_all()?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_private_dir(path)
}

pub(crate) fn check_private_dir(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && meta.permissions().mode() & 0o077 == 0 {
        Ok(())
    } else {
        Err(invalid(format!(
            "{} must be a private directory",
            path.display()
        )))
    }
}

/// Open a file for the adapter alone: never through a link, mode 0600, regular.
pub fn open_private(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let file = options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid(format!(
            "{} must be a private regular file",
            path.display()
        )));
    }
    Ok(file)
}

/// Write a new private file and sync it and its directory before reporting success.
pub fn write_new_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("missing parent directory"))?;
    let dir = File::open(parent)?;
    let mut file = open_private(path, OpenOptions::new().write(true).create_new(true))?;
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| dir.sync_all());
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

/// Replace a private file atomically and sync its directory.
pub(crate) fn replace_private(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("missing parent directory"))?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("missing filename"))?;
    let dir = File::open(parent)?;
    let mut file = tempfile::Builder::new()
        .prefix(&format!(".{}-", name.to_string_lossy()))
        .tempfile_in(parent)?;
    write(file.as_file_mut())?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    dir.sync_all()
}
