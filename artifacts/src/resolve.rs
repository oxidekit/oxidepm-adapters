//! Turn a path argument into the paths a rule is judged against.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use rustix::io::Errno;

use crate::rules::lexical;

/// Longest chain of symbolic links followed for one path.
const MAX_LINKS: usize = 40;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Resolved {
    /// The path as given, made absolute against the working directory, with `.` and `..`
    /// removed textually.
    pub lexical: PathBuf,
    /// The path with every existing symbolic link followed. Parts that do not exist are
    /// appended as written, with `..` applied textually after the last existing part.
    pub real: PathBuf,
    /// False when a link loop or an unreadable part stopped the resolution early.
    pub complete: bool,
}

impl Resolved {
    /// The distinct paths a rule is checked against, the resolved one first.
    pub fn candidates(&self) -> Vec<&Path> {
        let mut paths = vec![self.real.as_path()];
        if self.lexical != self.real {
            paths.push(self.lexical.as_path());
        }
        paths
    }
}

/// Resolve `arg` against `cwd`, which must be an absolute path.
pub fn resolve(cwd: &Path, arg: &str) -> io::Result<Resolved> {
    if arg.is_empty() || arg.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a path must not be empty or contain a NUL byte",
        ));
    }
    if !cwd.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the working directory must be an absolute path",
        ));
    }
    let absolute = cwd.join(arg);
    let (real, complete) = real_path(&absolute);
    Ok(Resolved {
        lexical: lexical(&absolute),
        real,
        complete,
    })
}

/// Follow symbolic links one by one, so a link that points at a missing target is still
/// followed and a missing part does not stop the walk.
pub fn real_path(absolute: &Path) -> (PathBuf, bool) {
    let mut pending: Vec<OsString> = Vec::new();
    push_components(&mut pending, absolute);
    let mut current = PathBuf::from("/");
    let mut links = 0usize;
    let mut complete = true;
    let mut follow = true;
    while let Some(name) = pending.pop() {
        if name == ".." {
            current.pop();
            continue;
        }
        let next = current.join(&name);
        match fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() && follow => {
                links += 1;
                if links > MAX_LINKS {
                    complete = false;
                    follow = false;
                    current = next;
                    continue;
                }
                match fs::read_link(&next) {
                    Ok(target) => {
                        if target.is_absolute() {
                            current = PathBuf::from("/");
                        }
                        push_components(&mut pending, &target);
                    }
                    Err(_) => {
                        complete = false;
                        current = next;
                    }
                }
            }
            Ok(_) => current = next,
            Err(error) if missing(&error) => current = next,
            Err(_) => {
                complete = false;
                current = next;
            }
        }
    }
    (current, complete)
}

fn push_components(pending: &mut Vec<OsString>, path: &Path) {
    for component in path.components().rev() {
        match component {
            Component::Normal(name) => pending.push(name.to_owned()),
            Component::ParentDir => pending.push("..".into()),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
}

fn missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(Errno::NOTDIR.raw_os_error())
}
