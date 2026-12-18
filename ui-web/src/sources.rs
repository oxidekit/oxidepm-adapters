//! Bounded JSON reads from directories inside the adapter's state.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use rustix::fd::OwnedFd;
use rustix::fs::{self, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::SourcesConfig;

mod presence;
mod roadmap;

const QUESTIONS: &str = "questions.jsonl";

const MAX_FILES: usize = 256;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_DEPTH: usize = 8;
const QUESTION_TAIL_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_ANSWER_BYTES: u64 = 32 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 32 * 1024;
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
pub const SAFE_OPEN: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);
const OPEN: OFlags = SAFE_OPEN.union(OFlags::RDONLY);
const ANSWERS: &str = "answers.jsonl";
const OPEN_ANSWERS: OFlags = SAFE_OPEN.union(OFlags::RDWR).union(OFlags::APPEND);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Machine,
    Agents,
    Items,
    Questions,
    Roadmap,
    Presence,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Self::Machine => "machine",
            Self::Agents => "agents",
            Self::Items => "items",
            Self::Questions => "questions",
            Self::Roadmap => "roadmap",
            Self::Presence => "presence",
        }
    }

    fn json_filename(self) -> Option<&'static str> {
        match self {
            Self::Machine => Some("machine.json"),
            Self::Agents => Some("agents.json"),
            Self::Items => Some("items.json"),
            Self::Presence => Some("presence.json"),
            Self::Roadmap | Self::Questions => None,
        }
    }

    pub(crate) fn default_stale_after_secs(self) -> u64 {
        match self {
            Self::Presence => 600,
            _ => 120,
        }
    }
}

#[derive(Clone)]
pub struct Sources {
    state: PathBuf,
    config: SourcesConfig,
}

pub struct SourceFile<T> {
    pub data: T,
    pub stale_since: Option<DateTime<Utc>>,
}

/// The file could not be read or did not meet the source contract.
#[derive(Debug)]
pub struct Unavailable;

#[derive(Serialize)]
pub struct SourceResponse<T> {
    status: &'static str,
    stale_since: Option<DateTime<Utc>>,
    data: T,
}

impl<T> SourceResponse<T> {
    pub fn new(available: bool, stale_since: Option<DateTime<Utc>>, data: T) -> Self {
        Self {
            status: if available { "ok" } else { "unavailable" },
            stale_since,
            data,
        }
    }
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

pub struct JsonLog {
    bytes: Vec<u8>,
    start: usize,
    partial_line: bool,
    pub modified: DateTime<Utc>,
}

impl JsonLog {
    pub fn size_bytes(&self) -> u64 {
        self.bytes.len() as u64
    }

    pub fn lines(&self) -> impl DoubleEndedIterator<Item = Option<Value>> + '_ {
        let complete = self.bytes[self.start..]
            .split_inclusive(|&byte| byte == b'\n')
            .map(|line| {
                let line = line.strip_suffix(b"\n").unwrap_or(line);
                (line.len() <= MAX_LINE_BYTES)
                    .then(|| parse_json(line))
                    .flatten()
            });
        self.partial_line
            .then_some(None)
            .into_iter()
            .chain(complete)
    }
}

pub struct JsonFiles {
    dir: Option<OwnedFd>,
    names: std::vec::IntoIter<OsString>,
    report: SourceReport,
}

impl Sources {
    pub fn new(state: PathBuf, config: SourcesConfig) -> Self {
        Self { state, config }
    }

    pub fn read<T>(
        &self,
        source: Source,
        parse: impl FnOnce(Value) -> Option<T>,
    ) -> Result<Option<SourceFile<T>>, Unavailable> {
        let Some(fd) = self.open_file(source.json_filename().ok_or(Unavailable)?)? else {
            return Ok(None);
        };
        let (file, _) = read_json(fd, source != Source::Items).ok_or(Unavailable)?;
        let data = parse(file.value).ok_or(Unavailable)?;
        Ok(Some(SourceFile {
            data,
            stale_since: self.stale_since(source, file.modified),
        }))
    }

    pub fn question_log(&self) -> Result<Option<JsonLog>, Unavailable> {
        self.read_log(QUESTIONS, QUESTION_TAIL_BYTES, true)
    }

    pub fn answer_log(&self) -> Result<Option<JsonLog>, Unavailable> {
        self.read_log(ANSWERS, MAX_ANSWER_BYTES, false)
    }

    pub fn checked_state(&self) -> rustix::io::Result<OwnedFd> {
        let state = self.open_state()?;
        check_directory(&state)?;
        Ok(state)
    }

    pub fn inbox_files(&self) -> Result<InboxFiles, Unavailable> {
        let state = self.checked_state().map_err(|_| Unavailable)?;
        let dir = open_sources_at(&state).map_err(|_| Unavailable)?;
        check_directory(&dir).map_err(|_| Unavailable)?;
        Ok(InboxFiles { dir })
    }

    pub fn stale_since(&self, source: Source, modified: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.stale_since_at(source, modified, Utc::now())
    }

    fn stale_since_at(
        &self,
        source: Source,
        modified: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let stale = now - modified > TimeDelta::seconds(self.stale_after_secs(source) as i64);
        stale.then_some(modified)
    }

    fn stale_after_secs(&self, source: Source) -> u64 {
        self.config.get(&source).map_or_else(
            || source.default_stale_after_secs(),
            |config| config.stale_after_secs,
        )
    }

    fn read_log(&self, name: &str, limit: u64, tail: bool) -> Result<Option<JsonLog>, Unavailable> {
        let Some(fd) = self.open_file(name)? else {
            return Ok(None);
        };
        let mut file = File::from(fd);
        let stat = fs::fstat(&file).map_err(|_| Unavailable)?;
        read_log(&mut file, &stat, limit, tail).map(Some)
    }

    fn open_file(&self, name: &str) -> Result<Option<OwnedFd>, Unavailable> {
        match self
            .open_sources()
            .and_then(|dir| fs::openat(dir, name, OPEN, Mode::empty()))
        {
            Ok(fd) => Ok(Some(fd)),
            Err(Errno::NOENT) => Ok(None),
            Err(_) => Err(Unavailable),
        }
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
                            .and_then(|stat| valid_file(&stat, MAX_FILE_BYTES));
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
        fs::openat(
            self.open_sources()?,
            name,
            OPEN | OFlags::DIRECTORY,
            Mode::empty(),
        )
    }

    fn open_sources(&self) -> rustix::io::Result<OwnedFd> {
        open_sources_at(&self.open_state()?)
    }

    fn open_state(&self) -> rustix::io::Result<OwnedFd> {
        fs::open(&self.state, OPEN | OFlags::DIRECTORY, Mode::empty())
    }
}

fn open_sources_at(state: &OwnedFd) -> rustix::io::Result<OwnedFd> {
    fs::openat(state, "sources", OPEN | OFlags::DIRECTORY, Mode::empty())
}

fn check_directory(dir: &OwnedFd) -> rustix::io::Result<()> {
    let stat = fs::fstat(dir)?;
    if owned_and_writable_by_owner_only(&stat) {
        Ok(())
    } else {
        Err(Errno::ACCESS)
    }
}

fn owned_and_writable_by_owner_only(stat: &Stat) -> bool {
    stat.st_uid == rustix::process::geteuid().as_raw() && stat.st_mode & 0o022 == 0
}

pub fn single_regular(stat: &Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
        && owned_and_writable_by_owner_only(stat)
        && stat.st_nlink == 1
}

fn check_regular(file: &File) -> Result<Stat, Unavailable> {
    let stat = fs::fstat(file).map_err(|_| Unavailable)?;
    single_regular(&stat).then_some(stat).ok_or(Unavailable)
}

fn read_log(file: &mut File, stat: &Stat, limit: u64, tail: bool) -> Result<JsonLog, Unavailable> {
    let modified = regular_file_modified(stat).ok_or(Unavailable)?;
    let size: u64 = stat.st_size.try_into().map_err(|_| Unavailable)?;
    if size > limit && !tail {
        return Err(Unavailable);
    }
    // Read one byte before the tail to tell a record boundary from a partial line.
    let offset = size.saturating_sub(limit + 1);
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| Unavailable)?;
    }
    let len = size - offset;
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(len)
        .read_to_end(&mut bytes)
        .map_err(|_| Unavailable)?;
    if bytes.len() as u64 != len {
        return Err(Unavailable);
    }
    let truncated = size > limit;
    let start = if truncated {
        bytes
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(bytes.len(), |i| i + 1)
    } else {
        0
    };
    Ok(JsonLog {
        partial_line: truncated && bytes.first() != Some(&b'\n'),
        bytes,
        start,
        modified,
    })
}

/// Directory checked for writes. The question and answer opens use this same descriptor.
pub struct InboxFiles {
    dir: OwnedFd,
}

pub struct LockedAnswers(File);

#[derive(Debug)]
pub enum AnswerStorage {
    Unavailable,
    Full,
}

impl InboxFiles {
    pub fn questions(&self) -> Result<JsonLog, Unavailable> {
        let mut file = File::from(
            fs::openat(&self.dir, QUESTIONS, OPEN, Mode::empty()).map_err(|_| Unavailable)?,
        );
        let stat = check_regular(&file)?;
        read_log(&mut file, &stat, QUESTION_TAIL_BYTES, true)
    }

    pub fn open_answers(&self) -> Result<Option<LockedAnswers>, Unavailable> {
        match fs::openat(&self.dir, ANSWERS, OPEN_ANSWERS, Mode::empty()) {
            Ok(fd) => lock_answers(fd).map(Some),
            Err(Errno::NOENT) => Ok(None),
            Err(_) => Err(Unavailable),
        }
    }

    pub fn open_or_create_answers(&self) -> Result<LockedAnswers, Unavailable> {
        let fd = fs::openat(
            &self.dir,
            ANSWERS,
            OPEN_ANSWERS | OFlags::CREATE,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| Unavailable)?;
        lock_answers(fd)
    }

    pub fn append_answer(&self, mut file: LockedAnswers, line: &[u8]) -> Result<(), Unavailable> {
        file.0.write_all(line).map_err(|_| Unavailable)?;
        file.0.sync_all().map_err(|_| Unavailable)?;
        fs::fsync(&self.dir).map_err(|_| Unavailable)
    }
}

impl LockedAnswers {
    pub fn read(&mut self) -> Result<JsonLog, AnswerStorage> {
        let stat = check_regular(&self.0).map_err(|_| AnswerStorage::Unavailable)?;
        if stat.st_size > MAX_ANSWER_BYTES as i64 {
            return Err(AnswerStorage::Full);
        }
        let log = read_log(&mut self.0, &stat, MAX_ANSWER_BYTES, false)
            .map_err(|_| AnswerStorage::Unavailable)?;
        if log.bytes.last().is_some_and(|byte| *byte != b'\n') {
            return Err(AnswerStorage::Unavailable);
        }
        Ok(log)
    }
}

fn lock_answers(fd: OwnedFd) -> Result<LockedAnswers, Unavailable> {
    let file = File::from(fd);
    check_regular(&file)?;
    fs::flock(&file, FlockOperation::NonBlockingLockExclusive).map_err(|_| Unavailable)?;
    Ok(LockedAnswers(file))
}

impl Iterator for JsonFiles {
    type Item = JsonFile;

    fn next(&mut self) -> Option<JsonFile> {
        let dir = self.dir.as_ref()?;
        for name in self.names.by_ref() {
            let file = fs::openat(dir, Path::new(&name), OPEN, Mode::empty())
                .ok()
                .and_then(|fd| read_json(fd, true));
            match file {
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

fn valid_file(stat: &Stat, limit: u64) -> Option<DateTime<Utc>> {
    if !(0..=limit as i64).contains(&stat.st_size) {
        return None;
    }
    regular_file_modified(stat)
}

fn regular_file_modified(stat: &Stat) -> Option<DateTime<Utc>> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || !owned_and_writable_by_owner_only(stat)
    {
        return None;
    }
    DateTime::from_timestamp(stat.st_mtime, stat.st_mtime_nsec.try_into().ok()?)
}

fn read_json(fd: OwnedFd, redact: bool) -> Option<(JsonFile, usize)> {
    let (bytes, modified) = read_json_bytes(fd, MAX_FILE_BYTES, false)?;
    let mut value = parse_json(&bytes)?;
    let redacted = if redact { sanitize(&mut value) } else { 0 };
    Some((JsonFile { value, modified }, redacted))
}

fn read_json_bytes(fd: OwnedFd, limit: u64, private: bool) -> Option<(Vec<u8>, DateTime<Utc>)> {
    let stat = fs::fstat(&fd).ok()?;
    let modified = valid_file(&stat, limit)?;
    if private && stat.st_mode & 0o077 != 0 {
        return None;
    }
    let mut bytes = Vec::new();
    File::from(fd)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    Some((bytes, modified))
}

fn read_strict_json(fd: OwnedFd, limit: u64) -> Result<(Vec<u8>, JsonFile), Unavailable> {
    let (bytes, modified) = read_json_bytes(fd, limit, true).ok_or(Unavailable)?;
    let value = parse_json(&bytes)
        .filter(safe_public_json)
        .ok_or(Unavailable)?;
    Ok((bytes, JsonFile { value, modified }))
}

fn safe_public_json(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.iter().all(|(key, value)| {
            !key.chars().any(char::is_control) && !denied_key(key) && safe_public_json(value)
        }),
        Value::Array(items) => items.iter().all(safe_public_json),
        Value::String(text) => !text.chars().any(char::is_control),
        _ => true,
    }
}

fn denied_key(key: &str) -> bool {
    let key: String = key
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    DENIED_KEYS.iter().any(|part| key.contains(part))
}

fn parse_json(bytes: &[u8]) -> Option<Value> {
    let value = serde_json::from_slice(bytes).ok()?;
    depth_ok(&value, 0).then_some(value)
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
                let denied = denied_key(key);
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

/// Clean published text before limiting it to a number of Unicode characters.
pub fn clean_display(text: &str, limit: usize) -> String {
    let mut chars = text.chars().peekable();
    let mut clean = String::new();
    let mut length = 0;
    while let Some(mut ch) = chars.next() {
        if ch == '\x1b' {
            ch = match chars.peek() {
                Some('[') => '\u{009b}',
                Some(']') => '\u{009d}',
                Some('P' | 'X' | '^' | '_') => '\u{0090}',
                _ => {
                    while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
                    chars.next_if(|c| ('0'..='~').contains(c));
                    continue;
                }
            };
            chars.next();
        }
        match ch {
            '\u{009b}' => {
                while chars.next_if(|c| (' '..='?').contains(c)).is_some() {}
                chars.next_if(|c| ('@'..='~').contains(c));
            }
            '\u{0090}' | '\u{0098}' | '\u{009d}'..='\u{009f}' => {
                let osc = ch == '\u{009d}';
                while let Some(next) = chars.next() {
                    if next == '\u{009c}'
                        || (osc && next == '\x07')
                        || (next == '\x1b' && chars.next_if_eq(&'\\').is_some())
                    {
                        break;
                    }
                }
            }
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => {}
            ch if ch.is_control() => {}
            ch => {
                if length == limit {
                    break;
                }
                clean.push(ch);
                length += 1;
            }
        }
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
    fn named_sources_read_only_their_file_formats() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("sources");
        let sources = Sources::new(state.path().to_path_buf(), SourcesConfig::default());
        assert!(sources.read(Source::Items, Some).unwrap().is_none());
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("items.json"), r#"[{"id":1}]"#).unwrap();
        let items = sources.read(Source::Items, Some).unwrap().unwrap();
        assert_eq!(items.data, json!([{"id": 1}]));
        assert_eq!(items.stale_since, None);

        let questions = dir.join("questions.jsonl");
        fs::write(&questions, "{\"id\":1}\ninvalid\n{\"id\":2}\n").unwrap();
        let log = sources.question_log().unwrap().unwrap();
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            [Some(json!({"id": 1})), None, Some(json!({"id": 2}))]
        );
    }

    #[test]
    fn question_log_reads_the_tail_and_counts_a_partial_line() {
        use std::io::Write as _;

        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("sources");
        fs::create_dir(&dir).unwrap();
        let mut file = File::create(dir.join("questions.jsonl")).unwrap();
        file.seek(SeekFrom::Start(QUESTION_TAIL_BYTES + 32))
            .unwrap();
        file.write_all(b"\n{\"id\":1}\n").unwrap();

        let sources = Sources::new(state.path().to_path_buf(), SourcesConfig::default());
        let log = sources.question_log().unwrap().unwrap();
        assert_eq!(
            log.lines().rev().collect::<Vec<_>>(),
            [Some(json!({"id": 1})), None]
        );
    }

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
        let mut files = Sources::new(state.path().to_path_buf(), SourcesConfig::default())
            .read_dir_json("lanes");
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
        let mut files = Sources::new(state.path().to_path_buf(), SourcesConfig::default())
            .read_dir_json("lanes");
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

    fn at(secs: i64, nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, nanos).unwrap()
    }

    #[test]
    fn source_response_stale_since_pins_auto_si_z() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        for (nanos, want) in [
            (0, "2026-12-10T12:34:56Z"),
            (120_000_000, "2026-12-10T12:34:56.120Z"),
            (123_400_000, "2026-12-10T12:34:56.123400Z"),
            (123_456_780, "2026-12-10T12:34:56.123456780Z"),
            (123_456_789, "2026-12-10T12:34:56.123456789Z"),
        ] {
            let resp = SourceResponse::new(true, Some(at(BASE, nanos)), json!({}));
            assert_eq!(
                serde_json::to_value(&resp).unwrap()["stale_since"],
                want,
                "nanos={nanos}"
            );
        }
    }
}
