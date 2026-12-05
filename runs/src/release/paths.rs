use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{openat2, Mode, OFlags, ResolveFlags, CWD};

use crate::verbs::usage;

pub(super) struct Location {
    root: PathBuf,
    pub relative: PathBuf,
    label: &'static str,
}

impl Location {
    pub fn new(root: &Path, source: &str, label: &'static str) -> io::Result<Self> {
        let path = Path::new(source);
        let bad_path = || usage(&format!("{label} must stay inside its permitted directory"));
        if source.is_empty() || source.len() > 4096 || source.chars().any(char::is_control) {
            return Err(bad_path());
        }
        let path = if path.is_absolute() {
            path.strip_prefix(root).map_err(|_| bad_path())?
        } else {
            path
        };
        let mut relative = PathBuf::new();
        for part in path.components() {
            match part {
                Component::Normal(name) => relative.push(name),
                Component::CurDir => {}
                _ => return Err(bad_path()),
            }
        }
        if relative.as_os_str().is_empty() {
            relative.push(".");
        }
        Ok(Self {
            root: root.into(),
            relative,
            label,
        })
    }

    pub fn path(&self) -> PathBuf {
        if self.relative == Path::new(".") {
            self.root.clone()
        } else {
            self.root.join(&self.relative)
        }
    }

    pub fn validate(&self, directory: bool) -> io::Result<bool> {
        match self.open(OFlags::PATH).and_then(|file| file.metadata()) {
            Ok(metadata) if correct_type(&metadata, directory) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            _ => Err(usage(&format!(
                "{} must have the expected file type and contain no symbolic links",
                self.label
            ))),
        }
    }

    pub fn directory(&self) -> io::Result<File> {
        self.open(OFlags::RDONLY | OFlags::DIRECTORY)
    }

    pub fn read(&self, limit: u64) -> io::Result<Vec<u8>> {
        let file = self.open(OFlags::RDONLY | OFlags::NONBLOCK)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > limit {
            return Err(io::Error::other(
                "input is not a regular file within the size limit",
            ));
        }
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(io::Error::other("input exceeds the size limit"));
        }
        Ok(bytes)
    }

    fn open(&self, flags: OFlags) -> io::Result<File> {
        let root = openat2(
            CWD,
            &self.root,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?;
        Ok(openat2(
            &root,
            &self.relative,
            flags | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        )?
        .into())
    }
}

fn correct_type(metadata: &Metadata, directory: bool) -> bool {
    if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    }
}
