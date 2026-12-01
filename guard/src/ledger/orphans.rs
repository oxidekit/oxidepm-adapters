use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustix::fs::{open, statat, AtFlags, Dir, DirEntry, FileType, Mode, OFlags};

use super::protect::Protection;
use super::scan::Budget;

pub(super) struct OrphanRoot {
    pub path: PathBuf,
    pub contains_lane: bool,
}

struct Parent {
    path: PathBuf,
    canonical: Option<PathBuf>,
    entries: Dir,
}

impl Parent {
    fn candidate(&self, entry: &DirEntry, configured: &Protection) -> Option<OrphanRoot> {
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..")
            || !matches!(entry.file_type(), FileType::Directory | FileType::Unknown)
        {
            return None;
        }
        let stat = statat(self.entries.fd().ok()?, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            return None;
        }
        let name = OsStr::from_bytes(name.to_bytes());
        let path = self.path.join(name);
        let canonical = self.canonical.as_ref().map(|p| p.join(name));
        let id = (stat.st_dev, stat.st_ino);
        let mut paths = std::iter::once(path.as_path()).chain(canonical.as_deref());
        if paths.clone().any(|p| configured.is_protected(p, id)) {
            return None;
        }
        let contains_lane = paths.any(|p| configured.has_descendant(p));
        Some(OrphanRoot {
            path,
            contains_lane,
        })
    }
}

pub(super) struct Discovery {
    parents: Vec<PathBuf>,
    configured_roots: Protection,
    next: usize,
    parent: Option<Parent>,
    roots: BTreeMap<PathBuf, bool>,
    pub due: Instant,
}

impl Discovery {
    pub fn new(parents: Vec<PathBuf>, roots: &[PathBuf], now: Instant) -> Self {
        Self {
            parents,
            configured_roots: Protection::new(roots, &[]),
            next: 0,
            parent: None,
            roots: BTreeMap::new(),
            due: now,
        }
    }

    pub fn step(
        &mut self,
        budget: Budget,
        now: Instant,
        interval: Duration,
    ) -> (u32, Option<impl Iterator<Item = OrphanRoot>>) {
        let started = Instant::now();
        let mut ops = 0;
        while ops < budget.max_ops && started.elapsed() < budget.max_time {
            ops += 1;
            if let Some(parent) = &mut self.parent {
                match parent.entries.read() {
                    Some(Ok(entry)) => {
                        if let Some(root) = parent.candidate(&entry, &self.configured_roots) {
                            self.roots.insert(root.path, root.contains_lane);
                        }
                    }
                    Some(Err(error)) => {
                        eprintln!("guard: orphan parent {:?}: {error}", parent.path);
                        self.parent = None;
                    }
                    None => self.parent = None,
                }
            } else if let Some(path) = self.parents.get(self.next) {
                self.next += 1;
                if self.configured_roots.check(path).is_none() {
                    let path: PathBuf = path.components().collect();
                    match open(
                        &path,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .and_then(Dir::new)
                    {
                        Ok(entries) => {
                            self.parent = Some(Parent {
                                path: path.clone(),
                                canonical: std::fs::canonicalize(&path).ok().filter(|p| p != &path),
                                entries,
                            });
                        }
                        Err(error) => eprintln!("guard: orphan parent {path:?}: {error}"),
                    }
                }
            } else {
                self.next = 0;
                self.due = now + interval;
                let roots = std::mem::take(&mut self.roots);
                return (
                    ops,
                    Some(roots.into_iter().map(|(path, contains_lane)| OrphanRoot {
                        path,
                        contains_lane,
                    })),
                );
            }
        }
        (ops, None)
    }
}
