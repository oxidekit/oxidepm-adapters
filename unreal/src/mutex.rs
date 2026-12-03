//! Advisory locks shared by Unreal command processes.

use std::fs::File;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use rustix::fs::{self, FlockOperation, Mode, OFlags};
use rustix::io::Errno;
use sha2::{Digest, Sha256};

pub const LOCK_DIR: &str = "unreal/locks";

/// Two names for the same directory share a lock. Different engine view paths have their own.
pub fn engine_id(engine: &Path) -> io::Result<String> {
    let engine = engine.canonicalize()?;
    let hex = format!(
        "{:x}",
        Sha256::digest(engine.as_os_str().as_encoded_bytes())
    );
    Ok(hex[..32].to_owned())
}

/// The open file description owns the lock. Leave the file in place on release so that every
/// process opening the same name continues to lock the same file.
pub struct EngineLock {
    _file: File,
}

impl EngineLock {
    pub fn try_acquire(state: &Path, engine_id: &str) -> io::Result<Option<Self>> {
        Self::try_named(&locks_dir(state)?, &format!("{engine_id}.lock"))
    }

    pub fn try_slot(state: &Path, slots: u8) -> io::Result<Option<Self>> {
        let dir = locks_dir(state)?;
        for slot in 0..slots {
            if let Some(lock) = Self::try_named(&dir, &format!("heavy-{slot}.lock"))? {
                return Ok(Some(lock));
            }
        }
        Ok(None)
    }

    pub fn try_package(state: &Path, id: &str) -> io::Result<Option<Self>> {
        Self::try_named(&locks_dir(state)?, &format!("{id}.lock"))
    }

    fn try_named(dir: &File, name: &str) -> io::Result<Option<Self>> {
        let file: File = fs::openat(
            dir,
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?
        .into();
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other("the lock must be a private regular file"));
        }
        match fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(Errno::WOULDBLOCK) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

fn locks_dir(state: &Path) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parent: File = fs::open(state, flags, Mode::empty())?.into();
    for child in ["unreal", "locks"] {
        match fs::mkdirat(&parent, child, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let dir: File = fs::openat(&parent, child, flags, Mode::empty())?.into();
        if dir.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other("the lock directory must be private"));
        }
        parent = dir;
    }
    Ok(parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn the_engine_id_follows_the_canonical_view_path() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        let alias = root.path().join("alias");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        symlink(&first, &alias).unwrap();
        let id = engine_id(&first).unwrap();
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(id, engine_id(&alias).unwrap());
        assert_ne!(id, engine_id(&second).unwrap());
    }

    #[test]
    fn locks_are_private_and_released_on_drop() {
        let state = tempfile::tempdir().unwrap();
        let first = EngineLock::try_acquire(state.path(), "engine")
            .unwrap()
            .unwrap();
        assert!(EngineLock::try_acquire(state.path(), "engine")
            .unwrap()
            .is_none());
        let dir = state.path().join("unreal/locks");
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(dir.join("engine.lock"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        drop(first);
        assert!(EngineLock::try_acquire(state.path(), "engine")
            .unwrap()
            .is_some());
    }

    #[test]
    fn a_symbolic_link_at_the_lock_path_is_refused() {
        let state = tempfile::tempdir().unwrap();
        drop(EngineLock::try_acquire(state.path(), "engine").unwrap());
        let lock = state.path().join("unreal/locks/engine.lock");
        let target = state.path().join("target");
        fs::write(&target, "contents").unwrap();
        if lock.exists() {
            fs::remove_file(&lock).unwrap();
        } else {
            fs::create_dir_all(lock.parent().unwrap()).unwrap();
        }
        symlink(&target, &lock).unwrap();
        assert!(EngineLock::try_acquire(state.path(), "engine").is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "contents");
    }
}
