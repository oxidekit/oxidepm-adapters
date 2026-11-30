//! Private state and a two-segment JSON Lines ledger.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use oxidepm_adapter_proto::messages::LogLine;
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};

use crate::delta::{Alert, Engine, Policy};
use crate::rules::Options;

const SEGMENT_BYTES: u64 = 64 * 1024;
const CHECKPOINT: &str = "items.json";
const STAGING: &str = "items.json.new";
const ACTIVE: &str = "sent.jsonl";
const PREVIOUS: &str = "sent.jsonl.1";
const EVIDENCE: &str = "log-evidence.jsonl";
const EVIDENCE_PREVIOUS: &str = "log-evidence.jsonl.1";
const EVIDENCE_BYTES: u64 = 256 * 1024;

#[derive(Serialize)]
pub struct LogEvidence {
    pub id: String,
    #[serde(skip)]
    pub captured_ms: u64,
    snippet: &'static str,
}

impl LogEvidence {
    pub(crate) fn new(app: u32, line: &LogLine, captured_ms: u64) -> Self {
        // The daemon scrubs known environment values. Keep only fixed diagnostic phrases here,
        // since any other part of the line can still contain secrets or terminal controls.
        let snippet = [
            (
                "Waiting for authentication",
                "Waiting for authentication [redacted]",
            ),
            ("Open this URL", "Open this URL [redacted]"),
            ("Please log in", "Please log in [redacted]"),
            ("rate limit", "rate limit [redacted]"),
            ("429", "429 [redacted]"),
            ("Waiting for input", "Waiting for input [redacted]"),
        ]
        .into_iter()
        .find_map(|(phrase, snippet)| line.line.contains(phrase).then_some(snippet))
        .unwrap_or("[redacted]");
        Self {
            id: format!("log:{app}:{}:{captured_ms}", line.seq),
            captured_ms,
            snippet,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Record {
    pub sequence: u64,
    pub at: u64,
    pub recipients: Vec<String>,
    pub disposition: Disposition,
    #[serde(flatten)]
    pub alert: Alert,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    WouldPublish,
}

#[derive(Default, Deserialize, Serialize)]
struct Checkpoint {
    engine: Engine,
    #[serde(default, skip_serializing_if = "Options::is_empty")]
    options: Options,
    sequence: u64,
    pending: Vec<Record>,
}

pub struct Store {
    dir: PathBuf,
    checkpoint: Checkpoint,
    ledger: Ledger,
    failed: bool,
}

impl Store {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let checkpoint: Checkpoint = match open_existing(&dir.join(CHECKPOINT), false)? {
            Some(file) => decode(file)?,
            None => Checkpoint::default(),
        };
        let mut ledger = Ledger::open(dir)?;
        if ledger.last_sequence() > checkpoint.sequence {
            return Err(invalid("Sentinel state is older than its ledger"));
        }
        ledger.flush(dir, &checkpoint.pending)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            checkpoint,
            ledger,
            failed: false,
        })
    }

    pub fn engine(&self) -> &Engine {
        &self.checkpoint.engine
    }

    pub fn records(&self) -> &[Record] {
        &self.ledger.records
    }

    pub fn write_log_evidence<'a>(
        &self,
        evidence: impl IntoIterator<Item = &'a LogEvidence>,
    ) -> io::Result<()> {
        let mut evidence = evidence.into_iter().peekable();
        if evidence.peek().is_none() {
            return Ok(());
        }
        let path = self.dir.join(EVIDENCE);
        let (mut file, mut bytes) = open_evidence(&path)?;
        for record in evidence {
            let mut line = serde_json::to_vec(record)?;
            line.push(b'\n');
            if bytes.saturating_add(line.len() as u64) > EVIDENCE_BYTES {
                file.sync_data()?;
                fs::rename(&path, self.dir.join(EVIDENCE_PREVIOUS))?;
                (file, bytes) = open_evidence(&path)?;
            }
            file.write_all(&line)?;
            bytes += line.len() as u64;
        }
        file.sync_data()?;
        File::open(&self.dir)?.sync_all()
    }

    pub fn update<T>(
        &mut self,
        now: u64,
        policy: Policy,
        change: impl FnOnce(&mut Engine) -> T,
    ) -> io::Result<T> {
        self.update_with_options(now, policy, |engine, _| change(engine))
    }

    pub fn update_with_options<T>(
        &mut self,
        now: u64,
        policy: Policy,
        change: impl FnOnce(&mut Engine, &mut Options) -> T,
    ) -> io::Result<T> {
        if self.failed {
            return Err(io::Error::other("restart Sentinel to reopen its state"));
        }
        let mut engine = self.checkpoint.engine.clone();
        let mut options = self.checkpoint.options.clone();
        let result = change(&mut engine, &mut options);
        let alerts = engine.due(now, policy);
        if engine != self.checkpoint.engine || options != self.checkpoint.options {
            if let Err(error) = self.commit(engine, options, now, alerts) {
                self.failed = true;
                return Err(error);
            }
        }
        Ok(result)
    }

    fn commit(
        &mut self,
        engine: Engine,
        options: Options,
        now: u64,
        alerts: Vec<Alert>,
    ) -> io::Result<()> {
        let mut sequence = self.checkpoint.sequence;
        let pending = alerts
            .into_iter()
            .map(|alert| {
                sequence = sequence
                    .checked_add(1)
                    .ok_or_else(|| invalid("Sentinel ledger sequence exhausted"))?;
                Ok(Record {
                    sequence,
                    at: now,
                    recipients: Vec::new(),
                    disposition: Disposition::WouldPublish,
                    alert,
                })
            })
            .collect::<io::Result<_>>()?;
        let checkpoint = Checkpoint {
            engine,
            options,
            sequence,
            pending,
        };
        // Save the baseline and records together. On reopen, append only sequences missing
        // from the ledger, including any record interrupted while its line was being written.
        save(&self.dir, &checkpoint)?;
        self.ledger.flush(&self.dir, &checkpoint.pending)?;
        self.checkpoint = checkpoint;
        Ok(())
    }
}

fn open_evidence(path: &Path) -> io::Result<(File, u64)> {
    let file = File::from(rustix::fs::open(
        path,
        OFlags::RDWR | OFlags::APPEND | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid("log evidence must be a private regular file"));
    }
    let mut bytes = meta.len();
    if bytes != 0 && bytes < EVIDENCE_BYTES {
        use std::os::unix::fs::FileExt as _;
        let mut last = [0];
        file.read_exact_at(&mut last, bytes - 1)?;
        if last[0] != b'\n' {
            // Keep an interrupted record from joining the next complete one.
            (&file).write_all(b"\n")?;
            bytes += 1;
        }
    }
    Ok((file, bytes))
}

struct Ledger {
    records: Vec<Record>,
    active_start: usize,
    active_bytes: u64,
}

impl Ledger {
    fn open(dir: &Path) -> io::Result<Self> {
        let mut records = Vec::new();
        read_segment(&dir.join(PREVIOUS), false, &mut records)?;
        let active_start = records.len();
        let active_bytes = read_segment(&dir.join(ACTIVE), true, &mut records)?;
        Ok(Self {
            records,
            active_start,
            active_bytes,
        })
    }

    fn last_sequence(&self) -> u64 {
        self.records.last().map_or(0, |record| record.sequence)
    }

    fn flush(&mut self, dir: &Path, pending: &[Record]) -> io::Result<()> {
        for record in pending {
            if record.sequence <= self.last_sequence() {
                continue;
            }
            let mut line = serde_json::to_vec(record)?;
            line.push(b'\n');
            let bytes = line.len() as u64;
            if bytes > SEGMENT_BYTES {
                return Err(invalid("Sentinel ledger record exceeds its segment size"));
            }
            let path = dir.join(ACTIVE);
            if self.active_bytes + bytes > SEGMENT_BYTES {
                fs::rename(&path, dir.join(PREVIOUS))?;
                File::open(dir)?.sync_all()?;
                self.records.drain(..self.active_start);
                self.active_start = self.records.len();
                self.active_bytes = 0;
            }
            let mut file = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)?;
            file.write_all(&line)?;
            file.sync_data()?;
            if self.active_bytes == 0 {
                File::open(dir)?.sync_all()?;
            }
            self.active_bytes += bytes;
            self.records.push(record.clone());
        }
        Ok(())
    }
}

fn read_segment(path: &Path, active: bool, records: &mut Vec<Record>) -> io::Result<u64> {
    let Some(mut file) = open_existing(path, active)? else {
        return Ok(0);
    };
    let mut bytes = Vec::new();
    (&mut file)
        .take(SEGMENT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > SEGMENT_BYTES {
        return Err(invalid("Sentinel ledger segment is too large"));
    }
    let complete = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |i| i + 1);
    if complete < bytes.len() {
        if !active {
            return Err(invalid("Sentinel's rotated ledger has an incomplete line"));
        }
        file.set_len(complete as u64)?;
        file.sync_data()?;
    }
    for line in bytes[..complete].split_inclusive(|byte| *byte == b'\n') {
        let record: Record = serde_json::from_slice(line)?;
        if record.sequence == 0
            || records
                .last()
                .is_some_and(|last| last.sequence.checked_add(1) != Some(record.sequence))
        {
            return Err(invalid("Sentinel ledger records are out of sequence"));
        }
        records.push(record);
    }
    Ok(complete as u64)
}

fn save(dir: &Path, checkpoint: &Checkpoint) -> io::Result<()> {
    let temporary = dir.join(STAGING);
    match fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec(checkpoint)?)?;
    file.sync_all()?;
    fs::rename(temporary, dir.join(CHECKPOINT))?;
    File::open(dir)?.sync_all()
}

fn open_existing(path: &Path, write: bool) -> io::Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o077 == 0 => OpenOptions::new()
            .read(true)
            .write(write)
            .open(path)
            .map(Some),
        Ok(_) => Err(invalid(format!(
            "{} must be a private regular file",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn decode(file: File) -> io::Result<Checkpoint> {
    Ok(serde_json::from_reader(io::BufReader::new(file))?)
}

fn invalid(detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail.into())
}
