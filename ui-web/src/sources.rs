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
    DateTime::from_timestamp(stat.st_mtime, stat.st_mtime_nsec.try_into().ok()?)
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};

    use serde_json::json;

    use super::*;

    #[test]
    fn the_directory_reader_selects_the_newest_files_first() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("sources/lanes");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..=MAX_FILES {
            let path = dir.join(format!("{i}.json"));
            fs::write(&path, i.to_string()).unwrap();
            File::open(&path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(i as u64))
                .unwrap();
        }
        fs::write(dir.join("in-progress.tmp"), "draft").unwrap();
        let mut files = Sources::new(state.path().to_path_buf()).read_dir_json("lanes");
        let values: Vec<_> = files
            .by_ref()
            .map(|row| row.value.as_u64().unwrap())
            .collect();
        assert_eq!(values, (1..=MAX_FILES as u64).rev().collect::<Vec<_>>());
        let report = files.report();
        assert_eq!(report.files, MAX_FILES);
        assert_eq!(report.rejected, 1);
    }

    #[test]
    fn the_reader_rejects_json_beyond_eight_levels() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("sources/lanes");
        fs::create_dir_all(&dir).unwrap();
        let json_at = |depth| format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
        fs::write(dir.join("allowed.json"), json_at(8)).unwrap();
        fs::write(dir.join("deep.json"), json_at(9)).unwrap();
        fs::write(dir.join("malformed.json"), "{").unwrap();
        let mut files = Sources::new(state.path().to_path_buf()).read_dir_json("lanes");
        assert_eq!(files.next().unwrap().value.to_string(), json_at(8));
        assert!(files.next().is_none());
        let report = files.report();
        assert_eq!(report.files, 1);
        assert_eq!(report.rejected, 2);
    }

    #[test]
    fn masking_covers_objects_inside_arrays() {
        let mut value = json!({"rows": [
            {"passwd_hash": "hidden", "SECRET": "hidden", "clientApiKey": "hidden"},
            {"Password": "hidden", "API_KEY": "hidden", "Authorization": "hidden"},
            {"sessionToken": "hidden", "credential": "hidden", "private_KEY": "hidden", "text": "line\nbreak"},
        ]});
        assert_eq!(sanitize(&mut value), 9);
        assert_eq!(value, json!({"rows": [{}, {}, {"text": "linebreak"}]}));
    }
}
