//! Bounded JSON reads from directories inside the adapter's state.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rustix::fd::OwnedFd;
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde::Serialize;
use serde_json::Value;

const MAX_FILES: usize = 256;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_DEPTH: usize = 8;
pub const MAX_TEXT_BYTES: usize = 2 * 1024;
const DENIED_KEYS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "authorization",
    "credential",
    "private_key",
];
const OPEN: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

#[derive(Clone)]
pub struct Sources {
    state: PathBuf,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "lowercase")]
enum SourceStatus {
    Ok,
    #[default]
    Missing,
}

#[derive(Default, Serialize)]
pub struct SourceReport {
    status: SourceStatus,
    pub files: usize,
    pub rejected: usize,
    pub redacted_keys: usize,
}

pub struct JsonFile {
    pub value: Value,
    pub modified: DateTime<Utc>,
}

pub struct JsonFiles {
    dir: Option<OwnedFd>,
    names: std::vec::IntoIter<OsString>,
    report: SourceReport,
}

impl Sources {
    pub fn new(state: PathBuf) -> Self {
        Self { state }
    }

    /// Read at most the newest 256 candidates. Keep the directory descriptor for all file opens.
    pub fn read_dir_json(&self, name: &str) -> JsonFiles {
        let mut report = SourceReport::default();
        let mut names = BinaryHeap::new();
        let dir = match self.open_dir(name) {
            Ok(dir) => Some(dir),
            Err(Errno::NOENT) => None,
            Err(_) => {
                report.rejected += 1;
                None
            }
        };
        if let Some(dir) = &dir {
            match Dir::read_from(dir) {
                Ok(entries) => {
                    report.status = SourceStatus::Ok;
                    for entry in entries {
                        let Ok(entry) = entry else {
                            report.rejected += 1;
                            break;
                        };
                        let filename = entry.file_name();
                        if !filename.to_bytes().ends_with(b".json") {
                            continue;
                        }
                        let modified = fs::statat(dir, filename, AtFlags::SYMLINK_NOFOLLOW)
                            .ok()
                            .and_then(|stat| valid_file(&stat));
                        let Some(modified) = modified else {
                            report.rejected += 1;
                            continue;
                        };
                        let filename =
                            OsString::from(std::ffi::OsStr::from_bytes(filename.to_bytes()));
                        names.push(Reverse((modified, filename)));
                        if names.len() > MAX_FILES {
                            names.pop();
                            report.rejected += 1;
                        }
                    }
                }
                Err(_) => report.rejected += 1,
            }
        }
        let names = names
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse((_, name))| name)
            .collect::<Vec<_>>()
            .into_iter();
        JsonFiles { dir, names, report }
    }

    fn open_dir(&self, name: &str) -> rustix::io::Result<OwnedFd> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(Errno::INVAL);
        }
        let flags = OPEN | OFlags::DIRECTORY;
        let state = fs::open(&self.state, flags, Mode::empty())?;
        let sources = fs::openat(&state, "sources", flags, Mode::empty())?;
        fs::openat(&sources, name, flags, Mode::empty())
    }
}

impl Iterator for JsonFiles {
    type Item = JsonFile;

    fn next(&mut self) -> Option<JsonFile> {
        let dir = self.dir.as_ref()?;
        for name in self.names.by_ref() {
            match read_json(dir, Path::new(&name)) {
                Some((file, redacted)) => {
                    self.report.files += 1;
                    self.report.redacted_keys += redacted;
                    return Some(file);
                }
                None => self.report.rejected += 1,
            }
        }
        None
    }
}

impl JsonFiles {
    pub fn report(self) -> SourceReport {
        self.report
    }
}

fn valid_file(stat: &Stat) -> Option<DateTime<Utc>> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || stat.st_mode & 0o022 != 0
        || !(0..=MAX_FILE_BYTES as i64).contains(&stat.st_size)
    {
        return None;
    }
    DateTime::from_timestamp(stat.st_mtime as i64, stat.st_mtime_nsec as u32)
}

fn read_json(dir: &OwnedFd, name: &Path) -> Option<(JsonFile, usize)> {
    let fd = fs::openat(dir, name, OPEN, Mode::empty()).ok()?;
    let modified = valid_file(&fs::fstat(&fd).ok()?)?;
    let mut bytes = Vec::new();
    File::from(fd)
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let mut value = serde_json::from_slice(&bytes).ok()?;
    if !depth_ok(&value, 0) {
        return None;
    }
    let redacted = sanitize(&mut value);
    Some((JsonFile { value, modified }, redacted))
}

fn depth_ok(value: &Value, depth: usize) -> bool {
    match value {
        Value::Object(fields) => {
            depth < MAX_DEPTH && fields.values().all(|value| depth_ok(value, depth + 1))
        }
        Value::Array(items) => {
            depth < MAX_DEPTH && items.iter().all(|value| depth_ok(value, depth + 1))
        }
        _ => true,
    }
}

fn sanitize(value: &mut Value) -> usize {
    match value {
        Value::Object(fields) => {
            let mut redacted = 0;
            fields.retain(|key, value| {
                redacted += sanitize(value);
                let key: String = key
                    .chars()
                    .filter(|c| !c.is_control())
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                let denied = DENIED_KEYS.iter().any(|part| key.contains(part));
                redacted += usize::from(denied);
                !denied
            });
            redacted
        }
        Value::Array(items) => items.iter_mut().map(sanitize).sum(),
        Value::String(text) => {
            *text = clean_text(text);
            0
        }
        _ => 0,
    }
}

pub fn clean_text(text: &str) -> String {
    let mut clean = String::new();
    for ch in text.chars().filter(|c| !c.is_control()) {
        if clean.len() + ch.len_utf8() > MAX_TEXT_BYTES {
            break;
        }
        clean.push(ch);
    }
    clean
}
