//! Open project files relative to the directory checked by the daemon.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use oxidepm_adapter_runs_kit::confine::confine;
use rustix::fs::{self as at, AtFlags, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use sha2::{Digest, Sha256};

use crate::spec::invalid;

pub(crate) struct Project {
    root: PathBuf,
    dir: File,
}

impl Project {
    pub fn open(cwd: &Path) -> io::Result<Self> {
        let root = fs::canonicalize(cwd)?;
        let dir = File::from(at::open(
            &root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        Ok(Self { root, dir })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve aliases in the project without following the final component of a target.
    pub fn path(&self, candidate: &str, follow_leaf: bool) -> io::Result<PathBuf> {
        let path = confine(&self.root, candidate).map_err(invalid)?;
        let name = path
            .file_name()
            .ok_or_else(|| invalid("missing filename"))?;
        let parent = path
            .parent()
            .ok_or_else(|| invalid("missing parent directory"))?;
        let resolved = if follow_leaf {
            fs::canonicalize(&path)?
        } else {
            fs::canonicalize(parent)?.join(name)
        };
        if resolved == self.root || !resolved.starts_with(&self.root) {
            return Err(invalid("path is outside the project directory"));
        }
        if resolved.to_str().is_none() {
            return Err(invalid("project paths must be valid UTF-8"));
        }
        Ok(resolved)
    }

    pub fn entry(&self, path: &Path) -> io::Result<Entry> {
        let parent = path
            .parent()
            .and_then(|parent| parent.strip_prefix(&self.root).ok())
            .ok_or_else(|| invalid("path is outside the project directory"))?;
        let name = path
            .file_name()
            .ok_or_else(|| invalid("missing filename"))?;
        let dir = if parent.as_os_str().is_empty() {
            self.dir.try_clone()?
        } else {
            File::from(at::openat2(
                &self.dir,
                parent,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
            )?)
        };
        Ok(Entry {
            dir,
            name: name.into(),
        })
    }
}

pub(crate) struct Entry {
    pub dir: File,
    pub name: OsString,
}

impl Entry {
    pub fn open(&self) -> io::Result<File> {
        regular(&self.dir, &self.name)
    }

    pub fn sibling(&self, suffix: &str, upgrade: &str) -> OsString {
        let mut name = self.name.clone();
        name.push(suffix);
        name.push(upgrade);
        name
    }

    pub fn require_missing(&self, name: &OsStr, upgrade: &str) -> io::Result<()> {
        match at::statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => Ok(()),
            Ok(_) => Err(invalid(format!(
                "{} already exists. Inspect the journal with oxidepm runs-upgrade status {upgrade}",
                name.to_string_lossy()
            ))),
            Err(error) => Err(error.into()),
        }
    }
}

pub(crate) fn regular(dir: &File, name: &OsStr) -> io::Result<File> {
    let fd = at::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        if error == Errno::LOOP {
            invalid(format!(
                "{} must be a regular file, not a symlink",
                name.to_string_lossy()
            ))
        } else {
            error.into()
        }
    })?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(invalid(format!(
            "{} must be a regular file",
            name.to_string_lossy()
        )));
    }
    Ok(file)
}

pub(crate) fn file_key(file: &File) -> io::Result<(u64, u64)> {
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

pub(crate) fn sha256(file: &mut File) -> io::Result<String> {
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

pub(crate) fn load_spec(project: &Project, candidate: &str) -> io::Result<crate::spec::Spec> {
    const MAX_BYTES: usize = 128 * 1024;
    let path = project.path(candidate, true)?;
    let mut input = String::new();
    project
        .entry(&path)?
        .open()?
        .take((MAX_BYTES + 1) as u64)
        .read_to_string(&mut input)?;
    if input.len() > MAX_BYTES {
        return Err(invalid("upgrade specs must be at most 128 KiB"));
    }
    crate::spec::Spec::parse(&input)
}
