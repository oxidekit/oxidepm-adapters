//! Bounded directory sizes from regular files, without following links.

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};

use crate::verbs::usage;

const MAX_ENTRIES: usize = 200_000;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(super) struct Disk {
    root: OwnedFd,
    path: PathBuf,
}

impl Disk {
    pub(super) fn new(path: &str, cwd: &Path, state: &Path) -> io::Result<Self> {
        let path = Path::new(path);
        if path.as_os_str().is_empty() || path.components().any(|c| c == Component::ParentDir) {
            return Err(usage(
                "--disk-dir must be a directory within the working directory or adapter state",
            ));
        }
        let state = state.canonicalize()?;
        let (root, path) = if !path.is_absolute() {
            (cwd, path)
        } else if let Ok(path) = path.strip_prefix(cwd) {
            (cwd, path)
        } else if let Ok(path) = path.strip_prefix(&state) {
            (state.as_path(), path)
        } else {
            return Err(usage(
                "--disk-dir must be within the working directory or adapter state",
            ));
        };
        if root.join(path).starts_with("/proc") {
            return Err(usage("--disk-dir must be a regular filesystem directory"));
        }
        let root = fs::open(root, DIRECTORY, Mode::empty())?;
        let disk = Self {
            root,
            path: path.into(),
        };
        disk.open()
            .map_err(|error| usage(&format!("--disk-dir: {error}")))?;
        Ok(disk)
    }

    fn open(&self) -> io::Result<OwnedFd> {
        let mut current = self.root.try_clone()?;
        check_fs(&current)?;
        for part in self.path.components() {
            if let Component::Normal(name) = part {
                current = open_directory(&current, name)?;
                check_fs(&current)?;
            }
        }
        Ok(current)
    }

    pub(super) fn size(&self, before: Instant) -> Option<u64> {
        let mut dirs = vec![Dir::new(self.open().ok()?).ok()?];
        let mut bytes = 0_u64;
        let mut count = 0;
        while let Some(dir) = dirs.last_mut() {
            let Some(entry) = dir.read() else {
                dirs.pop();
                continue;
            };
            let entry = entry.ok()?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            count += 1;
            if count > MAX_ENTRIES || Instant::now() >= before {
                return None;
            }
            let parent = dir.fd().ok()?;
            let stat = match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(rustix::io::Errno::NOENT) => continue,
                Err(_) => return None,
            };
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => {
                    bytes = bytes.checked_add(stat.st_size.try_into().ok()?)?
                }
                FileType::Directory => {
                    let child = match open_directory(parent, OsStr::from_bytes(name.to_bytes())) {
                        Ok(child) => child,
                        Err(
                            rustix::io::Errno::NOENT
                            | rustix::io::Errno::NOTDIR
                            | rustix::io::Errno::LOOP,
                        ) => continue,
                        Err(_) => return None,
                    };
                    if fs::fstatfs(&child).ok()?.f_type != fs::PROC_SUPER_MAGIC {
                        dirs.push(Dir::new(child).ok()?);
                    }
                }
                _ => {}
            }
        }
        Some(bytes)
    }
}

fn open_directory(parent: impl AsFd, name: &OsStr) -> rustix::io::Result<OwnedFd> {
    fs::openat(parent, name, DIRECTORY, Mode::empty())
}

fn check_fs(directory: impl AsFd) -> io::Result<()> {
    if fs::fstatfs(directory)?.f_type == fs::PROC_SUPER_MAGIC {
        return Err(usage("--disk-dir must be a regular filesystem directory"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_files_under_work_and_state_without_following_links() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("work");
        let state = root.path().join("state");
        std::fs::create_dir_all(cwd.join("results/nested")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(cwd.join("results/nested/file"), b"test bytes").unwrap();
        std::fs::write(state.join("outside"), b"state").unwrap();
        symlink(&state, cwd.join("results/link")).unwrap();
        symlink(&state, cwd.join("alias")).unwrap();
        let until = Instant::now() + std::time::Duration::from_secs(10);
        let disk = Disk::new("results", &cwd, &state).unwrap();
        assert_eq!(disk.size(until), Some(10));
        assert_eq!(
            Disk::new(state.to_str().unwrap(), &cwd, &state)
                .unwrap()
                .size(until),
            Some(5)
        );
        for path in ["alias", "results/link", "../state", "/proc", "/etc"] {
            assert!(Disk::new(path, &cwd, &state).is_err(), "{path}");
        }
    }
}
