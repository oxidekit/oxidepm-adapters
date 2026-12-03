//! Take read-only snapshots of the files a campaign is meant to preserve.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use rustix::fd::AsFd;
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

use crate::exec::inside;
use crate::files::invalid;
use crate::summary::clean_text;
use crate::verbs::usage;

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const MAX_REPORTED: usize = 5;

pub(super) fn check_scope(cwd: &Path, state_dir: &Path, paths: &[String]) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let state_dir = state_dir.canonicalize()?;
    for path in paths {
        let path = inside(path, cwd).map_err(|error| usage(&format!("protect path: {error}")))?;
        if path.starts_with(&state_dir) || state_dir.starts_with(&path) {
            return Err(usage("protected path overlaps adapter state"));
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    size: i64,
    modified_secs: i64,
    modified_nanos: i64,
}

#[derive(Default)]
pub(super) struct Snapshot {
    files: BTreeMap<PathBuf, FileStamp>,
    unreadable: BTreeSet<PathBuf>,
}

impl Snapshot {
    pub(super) fn capture(cwd: &Path, protect: &[String]) -> io::Result<Self> {
        let mut snapshot = Self::default();
        if protect.is_empty() {
            return Ok(snapshot);
        }
        let root = match fs::open(cwd, DIRECTORY, Mode::empty()) {
            Ok(root) => root,
            Err(error) => {
                snapshot.note_error(PathBuf::new(), error);
                return Ok(snapshot);
            }
        };
        for configured in protect {
            let path = Path::new(configured);
            let path = if path.is_absolute() {
                path.strip_prefix(cwd)
                    .map_err(|_| invalid("protect path is outside the working directory"))?
            } else {
                path
            };
            snapshot.scan_path(&root, path);
        }
        Ok(snapshot)
    }

    pub(super) fn changed(&self, after: &Self) -> Vec<String> {
        self.files
            .iter()
            .filter(|(path, stamp)| match after.files.get(*path) {
                Some(actual) => actual != *stamp,
                None => !path
                    .ancestors()
                    .any(|prefix| after.unreadable.contains(prefix)),
            })
            .take(MAX_REPORTED)
            .map(|(path, _)| display(path))
            .collect()
    }

    pub(super) fn unreadable_count(&self) -> usize {
        self.unreadable.len()
    }

    pub(super) fn unreadable_paths(&self) -> Vec<String> {
        self.unreadable
            .iter()
            .take(MAX_REPORTED)
            .map(|path| display(path))
            .collect()
    }

    fn scan_path(&mut self, root: &impl AsFd, path: &Path) {
        let mut components = path
            .components()
            .filter(|part| *part != Component::CurDir)
            .peekable();
        let mut current = None;
        let mut relative = PathBuf::new();
        while let Some(part) = components.next() {
            let Component::Normal(name) = part else {
                self.unreadable.insert(path.into());
                return;
            };
            let parent = current.as_ref().map_or_else(|| root.as_fd(), AsFd::as_fd);
            relative.push(name);
            if components.peek().is_none() {
                self.walk(parent, name, relative);
                return;
            }
            match fs::openat(parent, name, DIRECTORY, Mode::empty()) {
                Ok(dir) => current = Some(dir),
                Err(error) => {
                    self.note_error(relative, error);
                    return;
                }
            }
        }
        self.walk(root, OsStr::new("."), relative);
    }

    fn walk(&mut self, parent: impl AsFd, name: &OsStr, path: PathBuf) {
        let mut pending = Vec::new();
        if let Some(dir) = self.entry(parent, name, &path) {
            pending.push((path, dir));
        }
        while let Some((path, dir)) = pending.last_mut() {
            let entry = match dir.read() {
                Some(Ok(entry)) => entry,
                Some(Err(_)) => {
                    self.unreadable.insert(path.clone());
                    pending.pop();
                    continue;
                }
                None => {
                    pending.pop();
                    continue;
                }
            };
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            let name = OsStr::from_bytes(name);
            let child = path.join(name);
            match dir.fd() {
                Ok(parent) => {
                    if let Some(dir) = self.entry(parent, name, &child) {
                        pending.push((child, dir));
                    }
                }
                Err(error) => self.note_error(child, error),
            }
        }
    }

    fn entry(&mut self, parent: impl AsFd, name: &OsStr, path: &Path) -> Option<Dir> {
        let stat = match fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(error) => {
                self.note_error(path.into(), error);
                return None;
            }
        };
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => {
                self.files.insert(
                    path.into(),
                    FileStamp {
                        size: stat.st_size,
                        modified_secs: stat.st_mtime,
                        modified_nanos: stat.st_mtime_nsec as i64,
                    },
                );
            }
            FileType::Directory => {
                match fs::openat(parent, name, DIRECTORY, Mode::empty()).and_then(Dir::new) {
                    Ok(dir) => return Some(dir),
                    Err(error) => self.note_error(path.into(), error),
                }
            }
            _ => {}
        }
        None
    }

    fn note_error(&mut self, path: PathBuf, error: Errno) {
        if !matches!(error, Errno::NOENT | Errno::NOTDIR | Errno::LOOP) {
            self.unreadable.insert(path);
        }
    }
}

fn display(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        ".".into()
    } else {
        clean_text(&path.to_string_lossy())
    }
}
