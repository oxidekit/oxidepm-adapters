//! Descriptor-relative reads within a configured repository.

use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{openat2, Mode, OFlags, ResolveFlags, CWD};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const NO_LINKS: ResolveFlags = ResolveFlags::NO_SYMLINKS.union(ResolveFlags::NO_MAGICLINKS);

pub trait Opener {
    fn root(&self) -> &Path;
    fn open_file(&self, relative: &Path) -> io::Result<File>;
    fn open_dir(&self, relative: &Path) -> io::Result<File>;
    fn dir_identity(&self) -> Option<(u64, u64)> {
        None
    }
}

pub struct Confined {
    root: PathBuf,
    fd: File,
}

impl Confined {
    pub fn open(path: &Path) -> io::Result<Self> {
        let root = path.canonicalize()?;
        let fd = openat2(CWD, &root, DIRECTORY, Mode::empty(), NO_LINKS)?;
        Ok(Self {
            root,
            fd: File::from(fd),
        })
    }

    fn open_relative(&self, relative: &Path, flags: OFlags) -> io::Result<File> {
        if !relative
            .components()
            .all(|part| matches!(part, Component::CurDir | Component::Normal(_)))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "path leaves the configured root",
            ));
        }
        let relative = if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative
        };
        let fd = openat2(
            &self.fd,
            relative,
            flags,
            Mode::empty(),
            ResolveFlags::BENEATH | NO_LINKS,
        )?;
        Ok(File::from(fd))
    }
}

impl Opener for Confined {
    fn root(&self) -> &Path {
        &self.root
    }

    fn open_file(&self, relative: &Path) -> io::Result<File> {
        let file = self.open_relative(
            relative,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        )?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a regular file",
            ));
        }
        Ok(file)
    }

    fn open_dir(&self, relative: &Path) -> io::Result<File> {
        self.open_relative(relative, DIRECTORY)
    }

    fn dir_identity(&self) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let meta = self.fd.metadata().ok()?;
        Some((meta.dev(), meta.ino()))
    }
}
