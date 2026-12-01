//! A resumable, read-only walk over the roots of one lane.
//!
//! Each `step` does work up to a budget of operations and a time limit, then returns, so one
//! pass over a large tree spreads over many ticks. Directories are opened relative to the root
//! with symlink, mount and escape checks done by the kernel. Nothing is written or removed.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rustix::fs::{
    open, openat, openat2, statat, AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, Stat,
};

use super::btrfs_du::{self, Cursor, Totals, MAX_TRACKED_EXTENTS};
use super::cache::{Accuracy, Figure, Reach};
use super::protect::Protection;

const MAX_PROTECTED_HITS: usize = 64;

/// Work allowed in one step. Each directory entry, file open and extent read costs one operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub max_ops: u32,
    pub max_time: Duration,
}

/// What a step did.
#[derive(Debug)]
pub enum Step {
    More { ops: u32 },
    Done { ops: u32, figure: Box<Figure> },
}

struct Root {
    path: PathBuf,
    canonical: Option<PathBuf>,
    fd: OwnedFd,
    dev: u64,
    btrfs: bool,
}

struct OpenDir {
    root: usize,
    rel: PathBuf,
    fd: OwnedFd,
    entries: Dir,
}

struct OpenFile {
    cursor: Cursor,
}

#[derive(Default)]
struct Counts {
    files: u64,
    directories: u64,
    symlinks: u64,
    skipped_mounts: u64,
    unreadable: u64,
    apparent: u64,
    allocated: u64,
    extent_failures: u64,
    inode_overflow: bool,
}

pub struct LaneScan {
    roots: Vec<Root>,
    unreachable: Vec<(PathBuf, String)>,
    pending: Vec<(usize, PathBuf)>,
    dir: Option<OpenDir>,
    file: Option<OpenFile>,
    counts: Counts,
    totals: Totals,
    linked: HashSet<(u64, u64)>,
    extents: HashSet<u64>,
    protection: Arc<Protection>,
    protected_hits: Vec<String>,
    newest_modified: Option<DateTime<Utc>>,
}

impl LaneScan {
    /// Open the roots. A root that cannot be opened is recorded and left out.
    pub fn start(roots: &[PathBuf]) -> Self {
        Self::with_protection(roots, Arc::default())
    }

    pub fn with_protection(roots: &[PathBuf], protection: Arc<Protection>) -> Self {
        let mut opened = Vec::new();
        let mut unreachable = Vec::new();
        let mut protected_hits = Vec::new();
        let mut newest_modified = None;
        for path in roots {
            let opened_root = open_root(path);
            let root_id = || {
                opened_root
                    .as_ref()
                    .ok()
                    .map(|(_, stat)| (stat.st_dev, stat.st_ino))
            };
            if protected_hits.len() < MAX_PROTECTED_HITS
                && protection.check_with_id(path, root_id).is_some()
            {
                protected_hits.push(".".to_owned());
            }
            match opened_root {
                Ok((mut root, stat)) => {
                    newest_modified = newest_modified.max(modified(&stat));
                    if !protection.is_empty() {
                        root.canonical = std::fs::canonicalize(path).ok().filter(|p| p != path);
                    }
                    opened.push(root);
                }
                Err(reason) => unreachable.push((path.clone(), reason)),
            }
        }
        let pending = (0..opened.len())
            .rev()
            .map(|index| (index, PathBuf::new()))
            .collect();
        Self {
            roots: opened,
            unreachable,
            pending,
            dir: None,
            file: None,
            counts: Counts::default(),
            totals: Totals::default(),
            linked: HashSet::new(),
            extents: HashSet::new(),
            protection,
            protected_hits,
            newest_modified,
        }
    }

    /// Do up to one budget of work.
    pub fn step(&mut self, budget: Budget) -> Step {
        let started = Instant::now();
        let mut ops = 0u32;
        loop {
            if ops >= budget.max_ops
                || (ops.is_multiple_of(32) && started.elapsed() >= budget.max_time)
            {
                return Step::More { ops };
            }
            if let Some(file) = &mut self.file {
                ops += 1;
                match file.cursor.step(&mut self.extents, &mut self.totals) {
                    Ok(false) => {}
                    Ok(true) => self.file = None,
                    Err(_) => {
                        self.counts.extent_failures += 1;
                        self.file = None;
                    }
                }
                continue;
            }
            if self.dir.is_some() {
                ops += 1;
                self.read_entry();
                continue;
            }
            match self.pending.pop() {
                Some((root, rel)) => {
                    ops += 1;
                    self.open_dir(root, rel);
                }
                None => {
                    return Step::Done {
                        ops,
                        figure: Box::new(self.finish()),
                    }
                }
            }
        }
    }

    fn open_dir(&mut self, root_index: usize, rel: PathBuf) {
        let root = &self.roots[root_index];
        let fd = if rel.as_os_str().is_empty() {
            rustix::io::dup(&root.fd).map_err(io::Error::from)
        } else {
            openat2(
                &root.fd,
                &rel,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH
                    | ResolveFlags::NO_SYMLINKS
                    | ResolveFlags::NO_MAGICLINKS
                    | ResolveFlags::NO_XDEV,
            )
            .map_err(io::Error::from)
        };
        let opened = fd.and_then(|fd| {
            let entries = Dir::read_from(&fd).map_err(io::Error::from)?;
            Ok((fd, entries))
        });
        match opened {
            Ok((fd, entries)) => {
                self.dir = Some(OpenDir {
                    root: root_index,
                    rel,
                    fd,
                    entries,
                })
            }
            Err(_) => self.counts.unreadable += 1,
        }
    }

    fn read_entry(&mut self) {
        let Some(dir) = &mut self.dir else { return };
        let entry = match dir.entries.read() {
            None => {
                self.dir = None;
                return;
            }
            Some(Err(_)) => {
                self.counts.unreadable += 1;
                self.dir = None;
                return;
            }
            Some(Ok(entry)) => entry,
        };
        let name = entry.file_name();
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            return;
        }
        let Ok(stat) = statat(&dir.fd, name, AtFlags::SYMLINK_NOFOLLOW) else {
            self.counts.unreadable += 1;
            return;
        };
        let root = &self.roots[dir.root];
        self.newest_modified = self.newest_modified.max(modified(&stat));
        let name_path = Path::new(OsStr::from_bytes(bytes));
        if self.protected_hits.len() < MAX_PROTECTED_HITS && !self.protection.is_empty() {
            let rel = dir.rel.join(name_path);
            let id = (stat.st_dev, stat.st_ino);
            if self.protection.is_protected(&root.path.join(&rel), id)
                || root
                    .canonical
                    .as_ref()
                    .is_some_and(|path| self.protection.is_protected(&path.join(&rel), id))
            {
                self.protected_hits.push(rel.to_string_lossy().into_owned());
            }
        }
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                if stat.st_dev != root.dev {
                    self.counts.skipped_mounts += 1;
                } else {
                    self.counts.directories += 1;
                    let child = dir.rel.join(name_path);
                    self.pending.push((dir.root, child));
                }
            }
            FileType::Symlink => self.counts.symlinks += 1,
            FileType::RegularFile => {
                if stat.st_nlink > 1 {
                    let key = (stat.st_dev, stat.st_ino);
                    if self.linked.contains(&key) {
                        return;
                    }
                    if self.linked.len() < MAX_TRACKED_EXTENTS {
                        self.linked.insert(key);
                    } else {
                        self.counts.inode_overflow = true;
                    }
                }
                self.counts.files += 1;
                self.counts.apparent += stat.st_size.max(0) as u64;
                self.counts.allocated += (stat.st_blocks as u64).saturating_mul(512);
                if root.btrfs && stat.st_size > 0 {
                    match openat(
                        &dir.fd,
                        name,
                        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    ) {
                        Ok(fd) => {
                            self.file = Some(OpenFile {
                                cursor: Cursor::new(fd),
                            })
                        }
                        Err(_) => self.counts.extent_failures += 1,
                    }
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self) -> Figure {
        let counts = &self.counts;
        let all_btrfs = !self.roots.is_empty() && self.roots.iter().all(|root| root.btrfs);
        let any_btrfs = self.roots.iter().any(|root| root.btrfs);
        let mut notes = Vec::new();
        for (path, reason) in &self.unreachable {
            notes.push(format!("{}: {reason}", path.display()));
        }
        if counts.unreadable > 0 {
            notes.push(format!(
                "{} entries could not be read and are not counted",
                counts.unreadable
            ));
        }
        if counts.skipped_mounts > 0 {
            notes.push(format!(
                "{} directories on other devices or subvolumes were not entered",
                counts.skipped_mounts
            ));
        }
        let reach = if self.roots.is_empty() {
            Reach::Unreachable
        } else if self.unreachable.is_empty() {
            Reach::Ok
        } else {
            Reach::Partial
        };
        let mut exact = reach != Reach::Unreachable;
        let (own, shared);
        if all_btrfs && counts.extent_failures == 0 {
            own = Some(self.totals.exclusive);
            shared = Some(self.totals.shared);
            if self.totals.encoded {
                exact = false;
                notes.push("compressed extents are counted at their uncompressed size".to_owned());
            }
            if self.totals.overflow {
                exact = false;
                notes.push("too many shared extents to track; some may count twice".to_owned());
            }
        } else {
            own = None;
            shared = None;
            exact = false;
            if counts.extent_failures > 0 {
                notes.push(format!(
                    "extents of {} files could not be read; allocated bytes are an upper bound",
                    counts.extent_failures
                ));
            } else if any_btrfs {
                notes.push(
                    "lane spans file systems; own and shared bytes are unavailable".to_owned(),
                );
            } else if !self.roots.is_empty() {
                notes.push(
                    "file system is not btrfs; allocated bytes are an upper bound".to_owned(),
                );
            }
        }
        if counts.inode_overflow {
            exact = false;
            notes.push("too many hard links to track; some files may count twice".to_owned());
        }
        let filesystem = match (all_btrfs, any_btrfs) {
            (true, _) => "btrfs",
            (false, true) => "mixed",
            _ if self.roots.is_empty() => "unknown",
            _ => "other",
        };
        Figure {
            scanned_at: Utc::now(),
            reach,
            accuracy: if exact {
                Accuracy::Exact
            } else {
                Accuracy::UpperBound
            },
            apparent_bytes: counts.apparent,
            allocated_bytes: counts.allocated,
            own_bytes: own,
            shared_bytes: shared,
            files: counts.files,
            directories: counts.directories + self.roots.len() as u64,
            symlinks: counts.symlinks,
            skipped_mounts: counts.skipped_mounts,
            unreadable_entries: counts.unreadable,
            filesystem: filesystem.to_owned(),
            notes,
            protected_hits: std::mem::take(&mut self.protected_hits),
            newest_modified: self.newest_modified,
        }
    }
}

fn modified(stat: &Stat) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(stat.st_mtime, stat.st_mtime_nsec as u32)
}

fn open_root(path: &Path) -> Result<(Root, Stat), String> {
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| match error {
        rustix::io::Errno::ACCESS | rustix::io::Errno::PERM => {
            "not readable: the root is missing from the adapter's read grant or its permissions \
             deny access"
                .to_owned()
        }
        rustix::io::Errno::NOENT => "does not exist".to_owned(),
        rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP => {
            "must be a directory and not a symbolic link; configure the real path".to_owned()
        }
        other => format!("could not be opened: {other}"),
    })?;
    let stat = rustix::fs::fstat(&fd).map_err(|error| format!("could not be read: {error}"))?;
    let btrfs = btrfs_du::is_btrfs(fd.as_fd());
    Ok((
        Root {
            path: path.to_owned(),
            canonical: None,
            fd,
            dev: stat.st_dev,
            btrfs,
        },
        stat,
    ))
}
