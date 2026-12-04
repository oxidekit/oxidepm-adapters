use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use rustix::fs::{openat, openat2, Mode, OFlags, ResolveFlags, CWD};
use rustix::io::Errno;
use rustix::process::geteuid;

use crate::{Error, MAX_FILE_BYTES};

/// A verified daemon state directory held open while its entries are read.
pub struct State {
    path: PathBuf,
    dir: File,
    uid: u32,
}

#[derive(Clone, Copy)]
pub(crate) enum ReadError {
    Missing,
    File,
    TooLarge,
}

impl State {
    pub fn open(path: &Path) -> Result<Self, Error> {
        if !path.is_absolute()
            || path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(Error::StateDirectory);
        }
        let dir = File::from(
            openat2(
                CWD,
                path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .map_err(|_| Error::StateDirectory)?,
        );
        let meta = dir.metadata().map_err(|_| Error::StateDirectory)?;
        let uid = geteuid().as_raw();
        if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
            return Err(Error::StateDirectory);
        }
        Ok(Self {
            path: path.components().collect(),
            dir,
            uid,
        })
    }

    pub(crate) fn local_entry<'a>(&self, path: &'a str) -> Option<&'a str> {
        let root = self.path.to_str()?.trim_end_matches('/');
        let name = path.strip_prefix(root)?.strip_prefix('/')?;
        valid_component(name).then_some(name)
    }

    pub(crate) fn read_private(&self, name: &str) -> Result<Zeroizing<Vec<u8>>, ReadError> {
        if !valid_component(name) {
            return Err(ReadError::File);
        }
        let file = File::from(
            openat(
                &self.dir,
                name,
                OFlags::RDONLY
                    | OFlags::NOFOLLOW
                    | OFlags::NONBLOCK
                    | OFlags::NOCTTY
                    | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| {
                if error == Errno::NOENT {
                    ReadError::Missing
                } else {
                    ReadError::File
                }
            })?,
        );
        let meta = file.metadata().map_err(|_| ReadError::File)?;
        if !meta.is_file() || meta.uid() != self.uid || meta.mode() & 0o7777 != 0o600 {
            return Err(ReadError::File);
        }
        if meta.len() > MAX_FILE_BYTES as u64 {
            return Err(ReadError::TooLarge);
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_FILE_BYTES + 1));
        file.take((MAX_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| ReadError::File)?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(ReadError::TooLarge);
        }
        Ok(bytes)
    }
}

fn valid_component(name: &str) -> bool {
    !name.is_empty() && !matches!(name, "." | "..") && !name.contains(['/', '\0'])
}
