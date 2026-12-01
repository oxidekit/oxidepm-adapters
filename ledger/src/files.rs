use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use rustix::fs::{self as fd, AtFlags, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;

/// A held directory for state operations that must remain relative to the same directory.
pub struct PrivateDir(File);

impl PrivateDir {
    pub fn open(path: &Path) -> io::Result<Self> {
        let dir = fd::openat2(
            fd::CWD,
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )?;
        Self::checked(dir.into())
    }

    pub fn child(&self, name: &str, create: bool) -> io::Result<Option<Self>> {
        check_component(name)?;
        if create {
            match fd::mkdirat(&self.0, name, Mode::from_bits_truncate(0o700)) {
                Ok(()) => self.0.sync_all()?,
                Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        match fd::openat(
            &self.0,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(dir) => Self::checked(dir.into()).map(Some),
            Err(Errno::NOENT) if !create => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn file(&self, name: &str, flags: OFlags) -> io::Result<Option<File>> {
        check_component(name)?;
        let file: File = match fd::openat(
            &self.0,
            name,
            flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        ) {
            Ok(file) => file.into(),
            Err(Errno::NOENT) if !flags.contains(OFlags::CREATE) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.permissions().mode() & 0o077 != 0 {
            return Err(invalid(format!("{name} must be a private regular file")));
        }
        Ok(Some(file))
    }

    pub fn write_atomic(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        check_component(name)?;
        let staged = format!(".{name}.new");
        self.remove_if_present(&staged)?;
        let mut file = self
            .file(&staged, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?
            .ok_or_else(|| invalid("staged state file is missing"))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fd::renameat(&self.0, &staged, &self.0, name)?;
        self.sync()
    }

    pub fn remove_if_present(&self, name: &str) -> io::Result<()> {
        check_component(name)?;
        match fd::unlinkat(&self.0, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    fn checked(dir: File) -> io::Result<Self> {
        if dir.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(invalid("state directory must be private"));
        }
        Ok(Self(dir))
    }
}

fn check_component(name: &str) -> io::Result<()> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
        return Err(invalid("invalid state file name"));
    }
    Ok(())
}

pub fn private_dir(path: &Path, create: bool) -> io::Result<bool> {
    if create {
        match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        sync_dir(path.parent().expect("state subdirectory has a parent"))?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && meta.permissions().mode() & 0o077 == 0 => Ok(true),
        Ok(_) => Err(invalid(format!(
            "{} must be a private directory",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !create => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn open_private(path: &Path, options: &mut OpenOptions) -> io::Result<Option<File>> {
    let file = match options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid(format!(
            "{} must be a private regular file",
            path.display()
        )));
    }
    Ok(Some(file))
}

pub fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let staged = dir.join(format!(".{name}.new"));
    remove_if_present(&staged)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(staged, dir.join(name))?;
    sync_dir(dir)
}

pub fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

pub fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
