use std::fmt::Write;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::time::Instant;

use rustix::fs::{openat, statat, AtFlags, Dir, FileType, Mode, OFlags};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::checks::Check;
use super::spec::Artifacts;
use super::{check_time, CheckId};

const MAX_ENTRIES: usize = 4096;
const MAX_DEPTH: usize = 32;
const MAX_FILES: usize = 100;
const MAX_PATH_BYTES: usize = 256;
const MAX_HASH_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Default, Serialize)]
pub(super) struct Report {
    files: Vec<Artifact>,
    checksums: String,
    symlinks_skipped: usize,
    oversize: usize,
    complete: bool,
}

#[derive(Serialize)]
struct Artifact {
    path: String,
    size_bytes: u64,
}

pub(super) fn check(spec: Option<&Artifacts>, started: Instant) -> (Check, Option<Report>) {
    let id = CheckId::Artifacts;
    let Some(spec) = spec else {
        return (Check::skip(id, "no artifact directory was requested"), None);
    };
    let mut walk = Walk {
        started,
        max_bytes: spec.max_bytes,
        entries: 0,
        bytes: 0,
        report: Report::default(),
        hashes: Vec::new(),
    };
    let result = spec
        .dir
        .directory()
        .and_then(|root| walk.directory(&root, "", 0));
    walk.report.complete = result.is_ok();
    walk.report
        .files
        .sort_unstable_by(|a, b| a.path.cmp(&b.path));
    walk.hashes.sort_unstable();
    for (path, sha) in walk.hashes {
        if path.contains('\\') {
            let _ = writeln!(
                walk.report.checksums,
                "\\{sha}  {}",
                path.replace('\\', "\\\\")
            );
        } else {
            let _ = writeln!(walk.report.checksums, "{sha}  {path}");
        }
    }
    let check = if result.is_err() {
        Check::fail(
            id,
            "artifact_incomplete",
            "could not finish reading artifacts within the directory and byte limits",
        )
    } else if walk.report.oversize > 0 {
        Check::fail(
            id,
            "artifact_too_large",
            "one or more artifacts exceed the configured size limit",
        )
    } else {
        Check::pass(id, "artifact sizes and checksums recorded")
    };
    (check, Some(walk.report))
}

struct Walk {
    started: Instant,
    max_bytes: u64,
    entries: usize,
    bytes: u64,
    report: Report,
    hashes: Vec<(String, String)>,
}

impl Walk {
    fn directory(&mut self, dir: &File, prefix: &str, depth: usize) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(io::Error::other(
                "artifact directory exceeds the depth limit",
            ));
        }
        for entry in Dir::read_from(dir)? {
            check_time(self.started)?;
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            self.entries += 1;
            if self.entries > MAX_ENTRIES {
                return Err(io::Error::other(
                    "artifact directory exceeds the entry limit",
                ));
            }
            let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            let kind = FileType::from_raw_mode(stat.st_mode);
            if kind == FileType::Symlink {
                self.report.symlinks_skipped += 1;
                continue;
            }
            let part = name.to_str().map_err(io::Error::other)?;
            let path = format!("{prefix}{part}");
            if path.len() > MAX_PATH_BYTES
                || path
                    .chars()
                    .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
            {
                return Err(io::Error::other("artifact has an unsafe path"));
            }
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            match kind {
                FileType::Directory => {
                    let child = openat(dir, name, flags | OFlags::DIRECTORY, Mode::empty())?.into();
                    self.directory(&child, &format!("{path}/"), depth + 1)?;
                }
                FileType::RegularFile => {
                    if self.report.files.len() == MAX_FILES {
                        return Err(io::Error::other(
                            "artifact directory exceeds the file limit",
                        ));
                    }
                    let file = openat(dir, name, flags, Mode::empty())?.into();
                    self.file(path, file)?;
                }
                _ => {
                    return Err(io::Error::other(
                        "artifact is not a regular file or directory",
                    ))
                }
            }
        }
        Ok(())
    }

    fn file(&mut self, path: String, mut file: File) -> io::Result<()> {
        let before = file.metadata()?;
        if !before.is_file() {
            return Err(io::Error::other("artifact changed file type"));
        }
        let size = before.len();
        if size > self.max_bytes {
            self.report.files.push(Artifact {
                path,
                size_bytes: size,
            });
            self.report.oversize += 1;
            return Ok(());
        }
        if self.bytes + size > MAX_HASH_BYTES {
            return Err(io::Error::other(
                "artifact checks exceeded the total byte limit",
            ));
        }
        let mut sha = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        let mut remaining = size;
        while remaining != 0 {
            check_time(self.started)?;
            let n = remaining.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..n])?;
            sha.update(&buffer[..n]);
            remaining -= n as u64;
        }
        let after = file.metadata()?;
        if (
            before.len(),
            before.mtime(),
            before.mtime_nsec(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (
            after.len(),
            after.mtime(),
            after.mtime_nsec(),
            after.ctime(),
            after.ctime_nsec(),
        ) {
            return Err(io::Error::other("artifact changed during hashing"));
        }
        self.bytes += size;
        self.hashes
            .push((path.clone(), format!("{:x}", sha.finalize())));
        self.report.files.push(Artifact {
            path,
            size_bytes: size,
        });
        Ok(())
    }
}
