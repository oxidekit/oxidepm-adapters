//! Read the structured alert spool and checkpoint the records handed to the notifier.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{open, openat, Dir, Mode, OFlags};
use rustix::process::geteuid;
use serde::{Deserialize, Serialize};

use crate::event::{Alert, Severity};

const MAX_RECORD_BYTES: u64 = 2048;
const MAX_CHECKPOINT_BYTES: u64 = 24 * 1024;
const MAX_IDS: usize = 1024;
const READ_FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: u8,
    delivery_id: String,
    transition: String,
    item: String,
    kind: String,
    severity: Severity,
    app: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    reading: Option<u64>,
    evidence: Vec<String>,
    #[serde(rename = "at")]
    _at: u64,
}

impl Record {
    fn valid(&self) -> bool {
        self.schema == 1
            && valid_id(&self.delivery_id)
            && matches!(self.transition.as_str(), "NEW" | "WORSENING" | "RESOLVED")
            && matches!(self.severity, Severity::Warning | Severity::Critical)
            && self.item.chars().count() <= 128
            && self.kind.chars().count() <= 64
            && self.app.chars().count() <= 64
            && self.evidence.len() <= 32
            && self.evidence.iter().all(|id| id.chars().count() <= 96)
    }

    fn alert(&self) -> Alert {
        let name = clean(&self.app);
        let kind = clean(&self.kind);
        let reading = self
            .reading
            .map_or_else(|| "unknown".into(), |n| n.to_string());
        let mut alert = Alert::own(
            kind.as_str(),
            &format!("{} {kind} on {name} ({reading})", self.transition),
        );
        alert.name = name;
        alert.severity = self.severity;
        alert
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 20
        && !id.starts_with('0')
        && id.bytes().all(|b| b.is_ascii_digit())
}

fn clean(text: &str) -> String {
    let mut safe = String::new();
    let mut chars = text.chars().peekable();
    while let Some(mut ch) = chars.next() {
        if ch == '\x1b' {
            ch = match chars.peek() {
                Some('[') => '\u{009b}',
                Some(']') => '\u{009d}',
                Some('P' | 'X' | '^' | '_') => '\u{0090}',
                _ => {
                    while chars.next_if(|ch| (' '..='/').contains(ch)).is_some() {}
                    chars.next_if(|ch| ('0'..='~').contains(ch));
                    continue;
                }
            };
            chars.next();
        }
        match ch {
            '\u{009b}' => {
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            '\u{0090}' | '\u{0098}' | '\u{009d}'..='\u{009f}' => {
                let osc = ch == '\u{009d}';
                while let Some(ch) = chars.next() {
                    if ch == '\u{009c}' || (osc && ch == '\x07') {
                        break;
                    }
                    if ch == '\x1b' && chars.next_if_eq(&'\\').is_some() {
                        break;
                    }
                }
            }
            '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}' => {}
            ch if ch.is_control() => {}
            ch => safe.push(ch),
        }
    }
    safe
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    through: u64,
    ids: VecDeque<String>,
}

impl Checkpoint {
    fn load(path: &Path) -> io::Result<Self> {
        let fd = match open(path, READ_FILE, Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        let bytes = read_owned(File::from(fd), MAX_CHECKPOINT_BYTES, geteuid().as_raw())?;
        let checkpoint: Self = serde_json::from_slice(&bytes)?;
        if checkpoint.ids.len() > MAX_IDS || !checkpoint.ids.iter().all(|id| valid_id(id)) {
            return Err(io::Error::other("invalid delivery IDs"));
        }
        Ok(checkpoint)
    }

    fn remember(&mut self, id: String) {
        self.ids.push_front(id);
        self.ids.truncate(MAX_IDS);
    }
}

fn read_owned(file: File, limit: u64, uid: u32) -> io::Result<Vec<u8>> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != uid || metadata.len() > limit {
        return Err(io::Error::other("invalid spool file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("spool file grew past its size limit"));
    }
    Ok(bytes)
}

fn sequence(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(".json")?;
    if digits.len() != 20 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|&sequence| sequence != 0)
}

fn sequences(dir: &File) -> io::Result<Vec<u64>> {
    let mut sequences = Vec::new();
    for entry in Dir::read_from(dir)? {
        if let Some(sequence) = entry?.file_name().to_str().ok().and_then(sequence) {
            sequences.push(sequence);
        }
    }
    sequences.sort_unstable();
    Ok(sequences)
}

fn record(dir: &File, sequence: u64) -> Option<Record> {
    let fd = openat(
        dir,
        format!("{sequence:020}.json"),
        READ_FILE,
        Mode::empty(),
    )
    .ok()?;
    let bytes = read_owned(File::from(fd), MAX_RECORD_BYTES, geteuid().as_raw()).ok()?;
    let record: Record = serde_json::from_slice(&bytes).ok()?;
    record.valid().then_some(record)
}

pub fn poll(dir: &Path, path: &Path) -> Result<Vec<Alert>, String> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = open(dir, flags, Mode::empty())
        .map(File::from)
        .map_err(|e| format!("spool unreadable: {e}"))?;
    let sequences = sequences(&dir).map_err(|e| format!("spool unreadable: {e}"))?;
    let mut checkpoint =
        Checkpoint::load(path).map_err(|e| format!("spool checkpoint unreadable: {e}"))?;
    let before = checkpoint.through;
    if sequences.last().is_none_or(|&sequence| sequence <= before) {
        return Ok(Vec::new());
    }
    let mut alerts = Vec::new();
    let mut found_oldest = false;
    for sequence in sequences {
        if found_oldest && sequence <= before {
            continue;
        }
        let Some(record) = record(&dir, sequence) else {
            continue;
        };
        if !found_oldest {
            let missed = sequence.saturating_sub(before.saturating_add(1));
            if missed > 0 {
                let mut gap = Alert::own(
                    "sentinel_gap",
                    &format!("{missed} sentinel alerts were missed"),
                );
                gap.severity = Severity::Warning;
                alerts.push(gap);
            }
            found_oldest = true;
        }
        if sequence > before {
            checkpoint.through = sequence;
            if !checkpoint.ids.contains(&record.delivery_id) {
                alerts.push(record.alert());
                checkpoint.remember(record.delivery_id);
            }
        }
    }
    if checkpoint.through > before {
        // Save before queueing so a restart cannot offer the same records again.
        let bytes = serde_json::to_vec(&checkpoint)
            .map_err(|e| format!("spool checkpoint invalid: {e}"))?;
        oxidepm_core::fsutil::write_atomic(path, &bytes, true)
            .map_err(|e| format!("spool checkpoint unwritable: {e}"))?;
    }
    Ok(alerts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_owned_by_another_uid_is_refused() {
        let file = tempfile::tempfile().unwrap();
        let owner = file.metadata().unwrap().uid();
        assert!(read_owned(file.try_clone().unwrap(), 2048, owner).is_ok());
        assert!(read_owned(file, 2048, owner.wrapping_add(1)).is_err());
    }
}
