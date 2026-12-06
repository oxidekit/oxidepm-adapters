use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use rustix::fs::{
    fchmod, openat, openat2, renameat, unlinkat, AtFlags, Mode, OFlags, ResolveFlags, CWD,
};
use rustix::io::Errno;
use rustix::process::geteuid;
use rustix::rand::{getrandom, GetRandomFlags};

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

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn uid(&self) -> u32 {
        self.uid
    }

    pub(crate) fn write_private(&self, name: &str, bytes: &[u8]) -> Result<(), Error> {
        oxidepm_adapter_kit::state::StateDir::open(&self.path)
            .and_then(|state| state.write_private(name, bytes))
            .map_err(|_| Error::UsesFile)
    }

    pub(crate) fn local_entry<'a>(&self, path: &'a str) -> Option<&'a str> {
        let root = self.path.to_str()?.trim_end_matches('/');
        let name = path.strip_prefix(root)?.strip_prefix('/')?;
        valid_component(name).then_some(name)
    }

    pub(crate) fn read_private(&self, name: &str) -> Result<Zeroizing<Vec<u8>>, ReadError> {
        self.read_private_bounded(name, MAX_FILE_BYTES)
    }

    pub(crate) fn read_private_bounded(
        &self,
        name: &str,
        byte_limit: usize,
    ) -> Result<Zeroizing<Vec<u8>>, ReadError> {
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
        if meta.len() > byte_limit as u64 {
            return Err(ReadError::TooLarge);
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(byte_limit + 1));
        file.take((byte_limit + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| ReadError::File)?;
        if bytes.len() > byte_limit {
            return Err(ReadError::TooLarge);
        }
        Ok(bytes)
    }

    /// Write `bytes` to a fresh 0600 temporary file inside the held state directory and fsync it.
    /// Dropping the returned handle without calling [`StagedFile::commit`] removes the temp file.
    pub(crate) fn stage_private(
        &self,
        target_name: &str,
        bytes: &[u8],
    ) -> Result<StagedFile<'_>, Error> {
        if !valid_component(target_name) {
            return Err(Error::RotateWrite);
        }
        let mut random = [0u8; 16];
        getrandom(&mut random, GetRandomFlags::empty()).map_err(|_| Error::RotateWrite)?;
        let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let temp_name = format!(".{target_name}.{suffix}.tmp");

        let mut file = File::from(
            openat(
                &self.dir,
                &temp_name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )
            .map_err(|_| Error::RotateWrite)?,
        );
        let staged = StagedFile {
            state: self,
            temp_name,
            armed: true,
        };
        fchmod(&file, Mode::from_raw_mode(0o600)).map_err(|_| Error::RotateWrite)?;
        file.write_all(bytes).map_err(|_| Error::RotateWrite)?;
        file.sync_all().map_err(|_| Error::RotateWrite)?;
        drop(file);
        Ok(staged)
    }
}

/// A fresh 0600 temporary file in the held state directory awaiting atomic rename.
pub(crate) struct StagedFile<'a> {
    state: &'a State,
    temp_name: String,
    armed: bool,
}

impl StagedFile<'_> {
    /// Atomically replace `target_name` and fsync the state directory.
    pub(crate) fn commit(mut self, target_name: &str) -> Result<(), Error> {
        if !valid_component(target_name) {
            return Err(Error::RotateWrite);
        }
        renameat(
            &self.state.dir,
            &self.temp_name,
            &self.state.dir,
            target_name,
        )
        .map_err(|_| Error::RotateWrite)?;
        self.armed = false;
        self.state.dir.sync_all().map_err(|_| Error::RotateWrite)?;
        Ok(())
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = unlinkat(&self.state.dir, &self.temp_name, AtFlags::empty());
        }
    }
}

fn valid_component(name: &str) -> bool {
    !name.is_empty() && !matches!(name, "." | "..") && !name.contains(['/', '\0'])
}
