use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;

use rustix::fs::{self as fd, AtFlags, Mode, OFlags, RenameFlags, ResolveFlags};
use rustix::io::Errno;

use crate::manifest::hash_file::{hash_open_file, Failure};

const CONFINED: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_XDEV);

#[derive(Debug)]
pub enum Check {
    Skip(&'static str),
    Error(io::Error),
}

impl From<io::Error> for Check {
    fn from(error: io::Error) -> Self {
        Self::Error(error)
    }
}

impl From<Errno> for Check {
    fn from(error: Errno) -> Self {
        match error {
            Errno::NOENT => Self::Skip("missing"),
            Errno::LOOP | Errno::NOTDIR => Self::Skip("replaced"),
            Errno::XDEV => Self::Skip("shared"),
            Errno::AGAIN => Self::Skip("changed"),
            _ => Self::Error(error.into()),
        }
    }
}

pub struct Location<'a> {
    parent: File,
    parent_path: &'a str,
    name: &'a str,
}

impl<'a> Location<'a> {
    pub fn find(root: &File, path: &'a str, private: bool, create: bool) -> Result<Self, Check> {
        let (parent_path, name) = path.rsplit_once('/').unwrap_or((".", path));
        let parent = if private {
            private_dirs(root, parent_path, create)?
        } else {
            open(root, parent_path, OFlags::RDONLY | OFlags::DIRECTORY)?
        };
        Ok(Self {
            parent,
            parent_path,
            name,
        })
    }

    pub fn vacant(&self) -> Result<(), Check> {
        match fd::statat(&self.parent, self.name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => Ok(()),
            Ok(_) => Err(Check::Skip("destination exists")),
            Err(error) => Err(Check::from(error)),
        }
    }

    pub fn checked_file(&self, expected: Expected<'_>) -> Result<CheckedFile, Check> {
        let probe = open(&self.parent, self.name, OFlags::PATH)?;
        let found = probe.metadata()?;
        expected.check(&found)?;
        let mut file = open(&self.parent, self.name, OFlags::RDONLY | OFlags::NONBLOCK)?;
        let before = file.metadata()?;
        expected.check(&before)?;
        if stamp(&found) != stamp(&before) {
            return Err(Check::Skip("changed"));
        }
        let (digest, _) =
            hash_open_file(&mut file, &before, || true).map_err(|error| match error {
                Failure::Changed | Failure::SizeChanged => Check::Skip("changed"),
                _ => Check::Error(error.error(self.name)),
            })?;
        if digest != expected.sha256 {
            return Err(Check::Skip("changed"));
        }
        Ok(CheckedFile { file, before })
    }

    pub fn move_to(&self, root: &File, to: &Self, checked: &CheckedFile) -> Result<(), Check> {
        to.check_binding(root)?;
        self.recheck(root, checked)?;
        match fd::renameat_with(
            &self.parent,
            self.name,
            &to.parent,
            to.name,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(Errno::EXIST | Errno::NOTEMPTY) => return Err(Check::Skip("destination exists")),
            Err(Errno::NOENT) => return Err(Check::Skip("missing")),
            Err(error) => {
                return Err(Check::Error(io::Error::other(format!(
                    "atomic quarantine rename using renameat2 (RENAME_NOREPLACE) failed: {error}"
                ))))
            }
        }
        if let Err(error) = checked.check_moved(to) {
            // A directory entry can change between the last stat and rename. Put it
            // back only if the original name is still free.
            fd::renameat_with(
                &to.parent,
                to.name,
                &self.parent,
                self.name,
                RenameFlags::NOREPLACE,
            )
            .map_err(|failure| {
                Check::Error(io::Error::other(format!(
                    "quarantine rename could not be verified or reversed: {failure}"
                )))
            })?;
            self.parent.sync_all()?;
            to.parent.sync_all()?;
            return Err(error);
        }
        // A later writer can recover the intent if the move succeeded and a sync failed.
        self.parent.sync_all()?;
        to.parent.sync_all()?;
        Ok(())
    }

    pub fn recheck(&self, root: &File, checked: &CheckedFile) -> Result<(), Check> {
        self.check_binding(root)?;
        checked.check_name(self)
    }

    pub fn contains(&self, expected: Expected<'_>) -> Result<bool, Check> {
        match self.checked_file(expected) {
            Ok(_) => Ok(true),
            Err(Check::Skip(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn check_binding(&self, root: &File) -> Result<(), Check> {
        let current = open(root, self.parent_path, OFlags::PATH | OFlags::DIRECTORY)?.metadata()?;
        let expected = self.parent.metadata()?;
        if current.dev() != expected.dev() || current.ino() != expected.ino() {
            return Err(Check::Skip("replaced"));
        }
        Ok(())
    }
}

fn private_dirs(root: &File, path: &str, create: bool) -> Result<File, Check> {
    let mut dir = open(root, ".", OFlags::RDONLY | OFlags::DIRECTORY)?;
    for component in path.split('/') {
        if create {
            match fd::mkdirat(&dir, component, Mode::from_bits_truncate(0o700)) {
                Ok(()) => dir.sync_all()?,
                Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        dir = open(&dir, component, OFlags::RDONLY | OFlags::DIRECTORY)?;
        let meta = dir.metadata()?;
        if meta.mode() & 0o777 != 0o700 || meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(Check::Error(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "quarantine directories must be owned by the current user and have mode 0700",
            )));
        }
    }
    Ok(dir)
}

fn open(dir: &File, path: &str, flags: OFlags) -> Result<File, Check> {
    fd::openat2(dir, path, flags | OFlags::CLOEXEC, Mode::empty(), CONFINED)
        .map(File::from)
        .map_err(|error| match error {
            Errno::PERM | Errno::NOSYS | Errno::INVAL => Check::Error(io::Error::other(format!(
                "openat2 could not safely open an artifact path: {error}"
            ))),
            _ => Check::from(error),
        })
}

#[derive(Clone, Copy)]
pub struct Expected<'a> {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub sha256: &'a str,
    pub mtime: Option<(i64, i64)>,
}

impl Expected<'_> {
    fn check(self, file: &Metadata) -> Result<(), Check> {
        if !file.is_file() {
            return Err(Check::Skip("replaced"));
        }
        if file.dev() != self.dev || file.nlink() != 1 {
            return Err(Check::Skip("shared"));
        }
        if file.ino() != self.ino {
            return Err(Check::Skip("replaced"));
        }
        if file.len() != self.size || self.mtime.is_some_and(|time| time != mtime(file)) {
            return Err(Check::Skip("changed"));
        }
        Ok(())
    }
}

pub struct CheckedFile {
    file: File,
    before: Metadata,
}

impl CheckedFile {
    fn check_moved(&self, target: &Location<'_>) -> Result<(), Check> {
        let current = open(&target.parent, target.name, OFlags::PATH)?.metadata()?;
        if !current.is_file()
            || current.ino() != self.before.ino()
            || current.dev() != self.before.dev()
        {
            return Err(Check::Skip("replaced"));
        }
        if current.nlink() != 1 {
            return Err(Check::Skip("shared"));
        }
        if current.len() != self.before.len() || mtime(&current) != mtime(&self.before) {
            return Err(Check::Skip("changed"));
        }
        Ok(())
    }

    fn check_name(&self, source: &Location<'_>) -> Result<(), Check> {
        let current = open(&source.parent, source.name, OFlags::PATH)?.metadata()?;
        if !current.is_file()
            || current.ino() != self.before.ino()
            || current.dev() != self.before.dev()
        {
            return Err(Check::Skip("replaced"));
        }
        if current.nlink() != 1 {
            return Err(Check::Skip("shared"));
        }
        if stamp(&current) != stamp(&self.before)
            || stamp(&self.file.metadata()?) != stamp(&self.before)
        {
            return Err(Check::Skip("changed"));
        }
        Ok(())
    }
}

fn mtime(meta: &Metadata) -> (i64, i64) {
    (meta.mtime(), meta.mtime_nsec())
}

fn stamp(meta: &Metadata) -> (u64, (i64, i64), i64, i64) {
    (meta.len(), mtime(meta), meta.ctime(), meta.ctime_nsec())
}
