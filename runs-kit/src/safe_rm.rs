//! Walk a local tree through directory descriptors, with a fixed filesystem boundary.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::ptr::NonNull;

use crate::confine::absolute_without_parents;

/// Counts of removed directory entries and logical regular-file bytes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RemoveReport {
    pub files: u64,
    pub directories: u64,
    pub bytes: u64,
}

/// Remove a real directory strictly inside an existing, symlink-free base.
///
/// A filesystem error can leave a partially removed tree. Callers should keep the
/// tree and its ancestors under their control during the operation.
pub fn remove_tree(root: &Path, only_inside: &Path) -> io::Result<RemoveReport> {
    let base = absolute_without_parents(only_inside)?;
    let root = absolute_without_parents(root)?;
    let relative = root
        .strip_prefix(&base)
        .map_err(|_| invalid("removal root must be strictly inside the base directory"))?;
    let name = relative
        .file_name()
        .ok_or_else(|| invalid("removal root must be strictly inside the base directory"))?;
    let name = c_name(name)?;
    let mut parent = open_absolute(&base)?;
    let filesystem = Entry::on_fd(&parent)?.filesystem;
    for part in relative
        .parent()
        .expect("relative path has a name")
        .components()
    {
        parent = open_directory(parent.as_raw_fd(), &c_name(part.as_os_str())?, libc::O_PATH)?;
        filesystem.check(Entry::on_fd(&parent)?)?;
    }

    let fd = parent.as_raw_fd();
    let entry = Entry::at(fd, &name)?.ok_or_else(not_found)?;
    if !entry.is_dir() {
        return Err(invalid("removal root must be a real directory"));
    }
    let tree = open_checked_directory(fd, &name, entry, filesystem)?.ok_or_else(not_found)?;
    let mut report = RemoveReport::default();
    let mut walk = Walk {
        filesystem,
        action: Action::Remove(&mut report),
    };
    walk.contents(tree)?;
    walk.finish(fd, &name, Path::new(""), entry)?;
    Ok(report)
}

/// List relative entries in path order. Directories, links and special files have size zero.
pub fn list_tree(root: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    let root = open_absolute(&absolute_without_parents(root)?)?;
    let filesystem = Entry::on_fd(&root)?.filesystem;
    let tree = open_directory(root.as_raw_fd(), c".", libc::O_RDONLY)?;
    let mut entries = Vec::new();
    Walk {
        filesystem,
        action: Action::List(&mut entries),
    }
    .contents(tree)?;
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

enum Action<'a> {
    List(&'a mut Vec<(PathBuf, u64)>),
    Remove(&'a mut RemoveReport),
}

struct Walk<'a> {
    filesystem: Filesystem,
    action: Action<'a>,
}

struct OpenDirectory {
    reader: Directory,
    entry: Option<(CString, Entry)>,
}

impl Walk<'_> {
    fn contents(&mut self, root: OwnedFd) -> io::Result<()> {
        let mut open = vec![OpenDirectory {
            reader: Directory::new(root)?,
            entry: None,
        }];
        let mut relative = PathBuf::new();
        while let Some(current) = open.last_mut() {
            if let Some(name) = current.reader.next_name()? {
                relative.push(OsStr::from_bytes(name.to_bytes()));
                if let Some(child) = self.visit(current.reader.fd(), name, &relative)? {
                    open.push(child);
                    continue;
                }
                relative.pop();
            } else if let Some((name, entry)) = open.pop().and_then(|dir| dir.entry) {
                let parent = open.last().expect("a child has an open parent");
                self.finish(parent.reader.fd(), &name, &relative, entry)?;
                relative.pop();
            }
        }
        Ok(())
    }

    fn visit(
        &mut self,
        parent: RawFd,
        name: CString,
        relative: &Path,
    ) -> io::Result<Option<OpenDirectory>> {
        let Some(entry) = Entry::at(parent, &name)? else {
            return Ok(None);
        };
        self.filesystem.check(entry)?;
        if entry.is_dir() {
            let Some(child) = open_checked_directory(parent, &name, entry, self.filesystem)? else {
                return Ok(None);
            };
            Ok(Some(OpenDirectory {
                reader: Directory::new(child)?,
                entry: Some((name, entry)),
            }))
        } else {
            self.finish(parent, &name, relative, entry)?;
            Ok(None)
        }
    }

    fn finish(
        &mut self,
        parent: RawFd,
        name: &CStr,
        relative: &Path,
        entry: Entry,
    ) -> io::Result<()> {
        match &mut self.action {
            Action::List(entries) => entries.push((relative.to_owned(), entry.bytes)),
            Action::Remove(report) => {
                let Some(current) = Entry::at(parent, name)? else {
                    return Ok(());
                };
                entry.check_identity(current)?;
                let flags = if entry.is_dir() {
                    libc::AT_REMOVEDIR
                } else {
                    0
                };
                // SAFETY: The parent descriptor is open and name is a single NUL-terminated component.
                if unsafe { libc::unlinkat(parent, name.as_ptr(), flags) } != 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::NotFound {
                        return Ok(());
                    }
                    return Err(error);
                }
                if entry.is_dir() {
                    report.directories += 1;
                } else {
                    report.files += 1;
                    report.bytes = report.bytes.saturating_add(entry.bytes);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Filesystem {
    device: (u32, u32),
    mount: u64,
}

impl Filesystem {
    fn check(self, entry: Entry) -> io::Result<()> {
        if self != entry.filesystem {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Entry {
    filesystem: Filesystem,
    inode: u64,
    kind: libc::mode_t,
    bytes: u64,
}

impl Entry {
    fn at(parent: RawFd, name: &CStr) -> io::Result<Option<Self>> {
        present(Self::read(
            parent,
            name,
            libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT,
        ))
    }

    fn on_fd(directory: &OwnedFd) -> io::Result<Self> {
        Self::read(directory.as_raw_fd(), c"", libc::AT_EMPTY_PATH)
    }

    fn read(parent: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<Self> {
        const MASK: u32 =
            libc::STATX_TYPE | libc::STATX_INO | libc::STATX_SIZE | libc::STATX_MNT_ID;
        let mut stat = MaybeUninit::<libc::statx>::zeroed();
        // SAFETY: name is NUL-terminated and stat points to writable storage for the result.
        if unsafe {
            libc::syscall(
                libc::SYS_statx,
                parent,
                name.as_ptr(),
                flags,
                MASK,
                stat.as_mut_ptr(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The stat call succeeded and initialized the requested fields in this buffer.
        let stat = unsafe { stat.assume_init() };
        if stat.stx_mask & MASK != MASK {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "tree walk requires file and mount identity",
            ));
        }
        let kind = libc::mode_t::from(stat.stx_mode) & libc::S_IFMT;
        Ok(Self {
            filesystem: Filesystem {
                device: (stat.stx_dev_major, stat.stx_dev_minor),
                mount: stat.stx_mnt_id,
            },
            inode: stat.stx_ino,
            kind,
            bytes: if kind == libc::S_IFREG {
                stat.stx_size
            } else {
                0
            },
        })
    }

    fn is_dir(self) -> bool {
        self.kind == libc::S_IFDIR
    }

    fn check_identity(self, current: Self) -> io::Result<()> {
        self.filesystem.check(current)?;
        if self.inode != current.inode || self.kind != current.kind {
            return Err(io::Error::other(
                "directory entry changed during the tree walk",
            ));
        }
        Ok(())
    }
}

fn open_checked_directory(
    parent: RawFd,
    name: &CStr,
    expected: Entry,
    filesystem: Filesystem,
) -> io::Result<Option<OwnedFd>> {
    filesystem.check(expected)?;
    let Some(fd) = present(open_directory(parent, name, libc::O_RDONLY))? else {
        return Ok(None);
    };
    expected.check_identity(Entry::on_fd(&fd)?)?;
    Ok(Some(fd))
}

fn open_absolute(path: &Path) -> io::Result<OwnedFd> {
    let mut fd = open_directory(libc::AT_FDCWD, c"/", libc::O_PATH)?;
    for part in path.components() {
        if let Component::Normal(name) = part {
            fd = open_directory(fd.as_raw_fd(), &c_name(name)?, libc::O_PATH)?;
        }
    }
    Ok(fd)
}

fn open_directory(parent: RawFd, name: &CStr, access: libc::c_int) -> io::Result<OwnedFd> {
    let flags = access | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: name is a valid C string and none of the flags use the mode argument.
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor owned by this call.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| invalid("path contains NUL"))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn not_found() -> io::Error {
    io::Error::from_raw_os_error(libc::ENOENT)
}

fn present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

struct Directory {
    stream: NonNull<libc::DIR>,
    fd: RawFd,
}

impl Directory {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        // SAFETY: fd belongs to this call and is open for directory reads.
        let stream = NonNull::new(unsafe { libc::fdopendir(fd.as_raw_fd()) })
            .ok_or_else(io::Error::last_os_error)?;
        // A successful fdopendir transfers ownership to the directory stream.
        Ok(Self {
            stream,
            fd: fd.into_raw_fd(),
        })
    }

    fn fd(&self) -> RawFd {
        self.fd
    }

    fn next_name(&mut self) -> io::Result<Option<CString>> {
        loop {
            // SAFETY: errno is thread-local and the stream is exclusively borrowed.
            let entry = unsafe {
                *libc::__errno_location() = 0;
                libc::readdir(self.stream.as_ptr())
            };
            if entry.is_null() {
                let error = io::Error::last_os_error();
                return if error.raw_os_error() == Some(0) {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
            // SAFETY: Linux readdir returns a NUL-terminated name valid until the next read.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if name != c"." && name != c".." {
                return Ok(Some(name.to_owned()));
            }
        }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        // SAFETY: this value owns the stream and closedir releases its descriptor.
        unsafe { libc::closedir(self.stream.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_a_file_that_disappears_after_reading_its_name() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("gone");
        std::fs::write(&path, "data").unwrap();
        let fd = open_directory(
            libc::AT_FDCWD,
            &c_name(temp.path().as_os_str()).unwrap(),
            libc::O_RDONLY,
        )
        .unwrap();
        let filesystem = Entry::on_fd(&fd).unwrap().filesystem;
        let mut dir = Directory::new(fd).unwrap();
        let name = dir.next_name().unwrap().unwrap();
        assert_eq!(name.as_c_str(), c"gone");
        std::fs::remove_file(&path).unwrap();
        let mut report = RemoveReport::default();
        let mut walk = Walk {
            filesystem,
            action: Action::Remove(&mut report),
        };
        assert!(walk
            .visit(dir.fd(), name, Path::new("gone"))
            .unwrap()
            .is_none());
        assert_eq!(report, RemoveReport::default());
    }
}
