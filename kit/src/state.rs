use std::fs::{self, DirBuilder, File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{self, Component, Path, PathBuf};

use oxidepm_core::fsutil::write_atomic;

unsafe extern "C" {
    fn geteuid() -> u32;
}

/// Private files under a directory supplied by the daemon or another trusted caller.
/// The caller must use a parent path that other users cannot replace.
#[derive(Debug)]
pub struct StateDir {
    path: PathBuf,
    uid: u32,
}

impl StateDir {
    /// Open an existing directory or create it with owner-only permissions.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path::absolute(path)?;
        if path.components().any(|part| part == Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid state directory path",
            ));
        }
        // Rebuild from components to remove a trailing slash before checking for symlinks.
        let path: PathBuf = path.components().collect();
        // SAFETY: geteuid takes no arguments and always returns the current effective UID.
        let uid = unsafe { geteuid() };
        let state = Self { path, uid };
        match state.check_dir() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match DirBuilder::new().mode(0o700).create(&state.path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                state.check_dir()?;
            }
            result => result?,
        }
        Ok(state)
    }

    /// Atomically replace one file with a durable owner-only copy.
    pub fn write_private(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        write_atomic(&self.entry(name)?, bytes, true)
    }

    /// Read one owner-only regular file up to a caller-supplied byte cap.
    pub fn read_private(&self, name: &str, max_bytes: usize) -> io::Result<Vec<u8>> {
        let path = self.entry(name)?;
        self.check_file(&fs::symlink_metadata(&path)?)?;
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        self.check_file(&metadata)?;
        if metadata.len() > max_bytes as u64 {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        file.take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() > max_bytes {
            return Err(too_large());
        }
        Ok(bytes)
    }

    fn check_dir(&self) -> io::Result<()> {
        let metadata = fs::symlink_metadata(&self.path)?;
        if !metadata.is_dir() || metadata.uid() != self.uid || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "state directory must be owned by the current user and writable only by its owner",
            ));
        }
        Ok(())
    }

    fn check_file(&self, metadata: &Metadata) -> io::Result<()> {
        if !metadata.is_file() || metadata.uid() != self.uid || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "state entry must be an owner-only regular file",
            ));
        }
        Ok(())
    }

    fn entry(&self, name: &str) -> io::Result<PathBuf> {
        if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "state entry must have a single file name",
            ));
        }
        self.check_dir()?;
        Ok(self.path.join(name))
    }
}

fn too_large() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "state entry exceeds the read limit",
    )
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    use super::*;

    #[test]
    fn state_dir_refuses_symlink_and_open_permissions() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("state");
        let link = parent.path().join("link");
        StateDir::open(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
        let wrong_owner = StateDir {
            uid: fs::metadata(&path).unwrap().uid().wrapping_add(1),
            path: path.clone(),
        };
        assert_eq!(
            wrong_owner.check_dir().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        symlink(&path, &link).unwrap();
        for link in [&link, &link.join("."), &link.join("")] {
            assert!(StateDir::open(link).is_err(), "{}", link.display());
        }
        for mode in [0o720, 0o702] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(StateDir::open(&path).is_err(), "{mode:o}");
        }
    }

    #[test]
    fn state_dir_writes_are_private_and_atomic() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("state");
        let state = StateDir::open(&path).unwrap();
        let entry = path.join("entry");
        state.write_private("entry", b"first").unwrap();
        let before = fs::metadata(&entry).unwrap();
        state.write_private("entry", b"second").unwrap();
        let after = fs::metadata(&entry).unwrap();
        assert_eq!(after.mode() & 0o777, 0o600);
        assert_ne!(
            before.ino(),
            after.ino(),
            "the write should replace the file"
        );
        assert_eq!(state.read_private("entry", 6).unwrap(), b"second");
        assert!(state.read_private("entry", 5).is_err());
        for name in ["", ".", "..", "../entry", "nested/entry", "entry/"] {
            assert!(state.write_private(name, b"no").is_err(), "{name:?}");
            assert!(state.read_private(name, 6).is_err(), "{name:?}");
        }
        let link = path.join("link");
        symlink(&entry, &link).unwrap();
        assert!(state.read_private("link", 6).is_err());
        fs::set_permissions(entry, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(state.read_private("entry", 6).is_err());
    }
}
