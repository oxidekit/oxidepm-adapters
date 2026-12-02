use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{self as fd, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use sha2::{Digest, Sha256};

const CHUNK: usize = 64 * 1024;
const NO_LINKS: ResolveFlags = ResolveFlags::NO_SYMLINKS.union(ResolveFlags::NO_MAGICLINKS);
const BENEATH: ResolveFlags = ResolveFlags::BENEATH.union(NO_LINKS);

#[derive(Debug)]
pub(crate) enum Failure {
    Missing,
    NotRegular,
    SizeChanged,
    Changed,
    Unreadable(io::Error),
    Limit,
}

impl Failure {
    fn open(error: Errno) -> Self {
        match error {
            Errno::NOENT => Self::Missing,
            Errno::LOOP | Errno::NOTDIR | Errno::NXIO | Errno::NODEV => Self::NotRegular,
            _ => Self::Unreadable(io::Error::other(format!("openat2: {error}"))),
        }
    }

    pub fn error(self, path: &str) -> io::Error {
        let (kind, detail) = match self {
            Self::Missing => (io::ErrorKind::NotFound, "file is missing".into()),
            Self::NotRegular => (io::ErrorKind::InvalidInput, "not a regular file".into()),
            Self::SizeChanged | Self::Changed => (
                io::ErrorKind::InvalidData,
                "file changed during hashing".into(),
            ),
            Self::Unreadable(error) => (error.kind(), error.to_string()),
            Self::Limit => (io::ErrorKind::Other, "hashing limit reached".into()),
        };
        io::Error::new(kind, format!("{path:?}: {detail}"))
    }
}

pub(crate) fn open_root(path: &Path) -> io::Result<File> {
    // An invocation in a subdirectory has read access to its own subtree. The root
    // descriptor is only for path resolution and does not grant read access to siblings.
    fd::openat2(
        fd::CWD,
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        NO_LINKS,
    )
    .map(File::from)
    .map_err(|error| {
        io::Error::other(format!(
            "cannot open the artifact root with openat2: {error}"
        ))
    })
}

pub(super) fn hash(
    root: &File,
    path: &str,
    expected_size: Option<u64>,
    bytes_left: u64,
    within_time: impl FnMut() -> bool,
) -> Result<(String, u64), Failure> {
    let (mut file, before) = open_regular(root, path)?;
    if expected_size.is_some_and(|size| size != before.len()) {
        return Err(Failure::SizeChanged);
    }
    if before.len() > bytes_left {
        return Err(Failure::Limit);
    }
    hash_open_file(&mut file, &before, within_time)
}

pub(crate) fn open_regular(root: &File, path: &str) -> Result<(File, Metadata), Failure> {
    // Resolve and check the type without opening a device for reads.
    let probe = open(root, path, OFlags::PATH)?;
    let found = probe.metadata().map_err(Failure::Unreadable)?;
    if !found.is_file() {
        return Err(Failure::NotRegular);
    }
    let file = open(root, path, OFlags::RDONLY | OFlags::NONBLOCK)?;
    let before = file.metadata().map_err(Failure::Unreadable)?;
    if !before.is_file() {
        return Err(Failure::NotRegular);
    }
    if identity(&found) != identity(&before) {
        return Err(Failure::Changed);
    }
    Ok((file, before))
}

pub(super) fn open(root: &File, path: &str, flags: OFlags) -> Result<File, Failure> {
    fd::openat2(
        root,
        path,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        BENEATH,
    )
    .map(File::from)
    .map_err(Failure::open)
}

pub(super) fn hash_open_file(
    file: &mut File,
    before: &Metadata,
    mut within_time: impl FnMut() -> bool,
) -> Result<(String, u64), Failure> {
    let mut buffer = [0; CHUNK];
    let mut sha256 = Sha256::new();
    let mut size = 0u64;
    loop {
        if !within_time() {
            return Err(Failure::Limit);
        }
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) if n as u64 <= before.len() - size => {
                size += n as u64;
                sha256.update(&buffer[..n]);
            }
            Ok(_) => return Err(Failure::SizeChanged),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(Failure::Unreadable(error)),
        }
    }
    if !within_time() {
        return Err(Failure::Limit);
    }
    let after = file.metadata().map_err(Failure::Unreadable)?;
    if before.len() != after.len() || size != after.len() {
        return Err(Failure::SizeChanged);
    }
    if timestamps(before) != timestamps(&after) {
        return Err(Failure::Changed);
    }
    Ok((format!("{:x}", sha256.finalize()), after.len()))
}

fn identity(meta: &Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

pub(crate) fn timestamps(meta: &Metadata) -> (i64, i64, i64, i64) {
    (
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn a_file_that_grows_during_hashing_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build.log");
        std::fs::write(&path, [0; CHUNK]).unwrap();
        let root = open_root(dir.path()).unwrap();
        let (start, started) = channel();
        let (finish, finished) = channel();
        let writer = std::thread::spawn(move || {
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            OpenOptions::new()
                .append(true)
                .open(path)
                .unwrap()
                .write_all(b"more")
                .unwrap();
            finish.send(()).unwrap();
        });
        let mut checks = 0;
        let result = hash(&root, "build.log", None, u64::MAX, || {
            checks += 1;
            if checks == 2 {
                start.send(()).unwrap();
                finished.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            true
        });
        writer.join().unwrap();
        assert!(matches!(result, Err(Failure::SizeChanged)), "{result:?}");
    }
}
