//! The run record: one JSON line per event, appended and never rewritten. Each line names the
//! hash of the line before it, so an edit or a removed line is found by `verify`.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::caps::Caps;
use crate::files::{invalid, open_private, private_dir};

const FILE: &str = "records.jsonl";
const MAX_LINE: usize = 16 * 1024;

/// Where a run is. The first four are live; the rest end a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Preflight,
    Running,
    Judging,
    RollingBack,
    Passed,
    Failed,
    Capped,
    Aborted,
    RolledBack,
    Refused,
    Acknowledged,
}

impl State {
    pub fn is_final(self) -> bool {
        !matches!(
            self,
            State::Preflight | State::Running | State::Judging | State::RollingBack
        )
    }
}

/// What a record says about a run besides its state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Identity {
    pub run_id: String,
    pub verb: String,
    pub campaign: String,
    /// Hash of the verb, the campaign, the work directory and the command.
    pub scope_hash: String,
    /// What the work was made from, as the caller names it (a commit id for example).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_hash: Option<String>,
    pub caps: Caps,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub seq: u64,
    /// Hash of the previous line, or 64 zeros for the first.
    pub prev: String,
    pub at_ms: u64,
    #[serde(flatten)]
    pub run: Identity,
    pub state: State,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub detail: Value,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn new_run_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "r{:011x}-{:04x}{:04x}",
        now_ms(),
        std::process::id() & 0xffff,
        COUNTER.fetch_add(1, Ordering::Relaxed) & 0xffff
    )
}

pub fn scope_hash(verb: &str, campaign: &str, work_dir: &Path, command: &[String]) -> String {
    let mut hasher = Sha256::new();
    for part in [verb, campaign, &work_dir.to_string_lossy()]
        .into_iter()
        .chain(command.iter().map(String::as_str))
    {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn line_hash(line: &str) -> String {
    hex(&Sha256::digest(line.as_bytes()))
}

struct Tail {
    len: u64,
    seq: u64,
    hash: String,
}

/// The record file in the adapter state directory.
pub struct Store {
    dir: PathBuf,
    tail: Mutex<Tail>,
}

impl Store {
    /// Open the store under `state`, creating its private directory. The tail is read from the
    /// file, so the sequence goes on where a stopped adapter left it.
    pub fn open(state: &Path) -> io::Result<Store> {
        let dir = state.join("runs");
        private_dir(&dir)?;
        let mut opts = OpenOptions::new();
        opts.read(true).append(true).create(true);
        let file = open_private(&dir.join(FILE), &mut opts)?;
        file.lock_shared()?;
        let len = file.metadata()?.len();
        let tail = Self::read_tail(&dir.join(FILE), len)?;
        let store = Store {
            dir,
            tail: Mutex::new(tail),
        };
        Ok(store)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self) -> PathBuf {
        self.dir.join(FILE)
    }

    fn read_tail(path: &Path, len: u64) -> io::Result<Tail> {
        let lines = Self::read_file_lines(path)?;
        let Some(last) = lines.last() else {
            return Ok(Tail {
                len,
                seq: 0,
                hash: "0".repeat(64),
            });
        };
        let record: Record =
            serde_json::from_str(last).map_err(|e| invalid(format!("last record: {e}")))?;
        Ok(Tail {
            len,
            seq: record.seq,
            hash: line_hash(last),
        })
    }

    fn read_lines(&self) -> io::Result<Vec<String>> {
        Self::read_file_lines(&self.file())
    }

    /// The complete lines of the file. A last line without its newline is a write that a crash
    /// cut short; it is left out here and truncated away by the next append.
    fn read_file_lines(path: &Path) -> io::Result<Vec<String>> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        let mut bytes = Vec::new();
        open_private(path, &mut opts)?.read_to_end(&mut bytes)?;
        let complete = match bytes.iter().rposition(|&b| b == b'\n') {
            Some(at) => &bytes[..=at],
            None => &[],
        };
        let text = std::str::from_utf8(complete)
            .map_err(|e| invalid(format!("records file is not valid UTF-8: {e}")))?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    /// Append one record. Returns it as written.
    pub fn append(&self, run: &Identity, state: State, detail: Value) -> io::Result<Record> {
        let mut tail = self.tail.lock().unwrap();
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        let mut file = open_private(&self.file(), &mut opts)?;
        file.lock()?;
        let mut len = file.seek(SeekFrom::End(0))?;
        if len > 0 {
            file.seek(SeekFrom::Start(len - 1))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.seek(SeekFrom::Start(0))?;
                let mut content = Vec::with_capacity(len as usize);
                file.read_to_end(&mut content)?;
                let clean = content
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or(0, |at| at + 1) as u64;
                file.set_len(clean)?;
                file.sync_all()?;
                len = clean;
            }
        }
        // A different invocation can append while this run is supervising its program.
        if len != tail.len {
            *tail = Self::read_tail(&self.file(), len)?;
        }
        let record = Record {
            seq: tail.seq + 1,
            prev: tail.hash.clone(),
            at_ms: now_ms(),
            run: run.clone(),
            state,
            detail,
        };
        let line = serde_json::to_string(&record).map_err(io::Error::other)?;
        if line.len() > MAX_LINE {
            return Err(invalid("a record is longer than 16 KiB"));
        }
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        file.seek(SeekFrom::Start(len))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        tail.len = len + bytes.len() as u64;
        tail.seq = record.seq;
        tail.hash = line_hash(&line);
        Ok(record)
    }

    /// Every record, in order.
    pub fn records(&self) -> io::Result<Vec<Record>> {
        self.read_lines()?
            .iter()
            .enumerate()
            .map(|(i, line)| {
                serde_json::from_str(line)
                    .map_err(|e| invalid(format!("record line {}: {e}", i + 1)))
            })
            .collect()
    }

    /// Check the chain. Returns how many records it holds.
    pub fn verify(&self) -> io::Result<u64> {
        let mut prev = "0".repeat(64);
        let mut count = 0;
        for (i, line) in self.read_lines()?.iter().enumerate() {
            let record: Record = serde_json::from_str(line)
                .map_err(|e| invalid(format!("record line {}: {e}", i + 1)))?;
            if record.seq != i as u64 + 1 {
                return Err(invalid(format!("record line {}: sequence break", i + 1)));
            }
            if record.prev != prev {
                return Err(invalid(format!("record line {}: chain break", i + 1)));
            }
            prev = line_hash(line);
            count += 1;
        }
        Ok(count)
    }

    /// One entry per run: its last record, latest run first.
    pub fn runs(&self, campaign: Option<&str>) -> io::Result<Vec<Record>> {
        let mut last: BTreeMap<String, Record> = BTreeMap::new();
        for record in self.records()? {
            last.insert(record.run.run_id.clone(), record);
        }
        let mut runs: Vec<Record> = last
            .into_values()
            .filter(|r| campaign.is_none_or(|c| r.run.campaign == c))
            .collect();
        runs.sort_by_key(|r| std::cmp::Reverse(r.seq));
        Ok(runs)
    }

    pub fn history(&self, run_id: &str) -> io::Result<Vec<Record>> {
        Ok(self
            .records()?
            .into_iter()
            .filter(|r| r.run.run_id == run_id)
            .collect())
    }
}

/// A short JSON view of a record for people and for `--json`.
pub fn view(record: &Record) -> Value {
    json!({
        "seq": record.seq,
        "at_ms": record.at_ms,
        "run_id": record.run.run_id,
        "verb": record.run.verb,
        "campaign": record.run.campaign,
        "state": record.state,
        "scope_hash": record.run.scope_hash,
        "source_id": record.run.source_id,
        "tree_hash": record.run.tree_hash,
        "caps": record.run.caps,
        "detail": record.detail,
    })
}
