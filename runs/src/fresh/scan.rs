use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path};

use regex::Regex;

use crate::caps::MAX_WALL_SECS;
use crate::summary::clean_text;
use crate::STOPPING;
use std::sync::atomic::Ordering;
use std::time::Instant;

const MAX_FILE: u64 = 1024 * 1024;
const BINARY_PREFIX: usize = 8192;
const MAX_HITS: usize = 100;

pub(super) fn scan(
    repo: &Path,
    tracked: File,
    patterns: &[Regex],
    started: Instant,
) -> io::Result<Vec<String>> {
    let mut hits = Vec::new();
    if patterns.is_empty() {
        return Ok(hits);
    }
    for path in BufReader::new(tracked).split(0) {
        if STOPPING.load(Ordering::Relaxed) {
            return Err(io::Error::other("the adapter was stopping"));
        }
        if started.elapsed().as_secs() >= MAX_WALL_SECS {
            return Err(io::Error::other("the scan reached its time limit"));
        }
        let raw = path?;
        let relative = Path::new(OsStr::from_bytes(&raw));
        if raw.is_empty()
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(io::Error::other("git returned an invalid tracked path"));
        }
        let path = repo.join(relative);
        if !fs::symlink_metadata(&path)?.is_file() || path.canonicalize()? != path {
            continue;
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > MAX_FILE {
            continue;
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE || bytes[..bytes.len().min(BINARY_PREFIX)].contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let path = clean_text(&relative.to_string_lossy());
        for (line, text) in text.lines().enumerate() {
            for (index, pattern) in patterns.iter().enumerate() {
                if pattern.is_match(text) {
                    hits.push(format!("{path}:{}:{}", line + 1, index + 1));
                    if hits.len() == MAX_HITS {
                        return Ok(hits);
                    }
                }
            }
        }
    }
    Ok(hits)
}
