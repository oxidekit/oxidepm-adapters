//! Private state and rotating alert and feedback logs.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use oxidepm_adapter_proto::messages::LogLine;
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};

use crate::canary::{Entry, Registry};
use crate::config::OutputConfig;
use crate::delta::{Alert, Engine, Feedback, Item, Policy, Transition};
use crate::explain_attach::{AttachError, Explanation, Explanations};
use crate::out::{self, Outputs};
use crate::rules::logpat::{CanaryMatches, KEYRING_PROMPTS};
use crate::rules::{clean_with_limit, Options};

const SEGMENT_BYTES: u64 = 64 * 1024;
const CHECKPOINT: &str = "items.json";
const STAGING: &str = "items.json.new";
const ACTIVE: &str = "sent.jsonl";
const PREVIOUS: &str = "sent.jsonl.1";
const EVIDENCE: &str = "log-evidence.jsonl";
const EVIDENCE_PREVIOUS: &str = "log-evidence.jsonl.1";
const EVIDENCE_BYTES: u64 = 256 * 1024;
const FEEDBACK: &str = "feedback.jsonl";
const FEEDBACK_PREVIOUS: &str = "feedback.jsonl.1";
const FEEDBACK_BYTES: u64 = 256 * 1024;
const NOTE_CHARS: usize = 200;
const UNLOCK_REQUEST_INTERVAL_MS: u64 = 30 * 60 * 1000;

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
        .or_else(|| {
            KEYRING_PROMPTS
                .iter()
                .any(|phrase| line.line.contains(phrase))
                .then_some("Keyring prompt [redacted]")
        })
        .unwrap_or("[redacted]");
        Self {
            snippet,
            ..Self::redacted(app, line.seq, captured_ms)
        }
    }

    pub(crate) fn redacted(app: u32, seq: u64, captured_ms: u64) -> Self {
        Self {
            id: format!("log:{app}:{seq}:{captured_ms}"),
            captured_ms,
            snippet: "[redacted]",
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

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct RuleStats {
    pub sent: u64,
    pub resolved: u64,
    pub wrong: u64,
}

#[derive(Deserialize, Serialize)]
struct FeedbackRecord {
    at: u64,
    item: String,
    kind: String,
    subject: String,
    verdict: Feedback,
    note: String,
}

#[derive(Default, Deserialize, Serialize)]
struct Checkpoint {
    engine: Engine,
    #[serde(default, skip_serializing_if = "Options::is_empty")]
    options: Options,
    sequence: u64,
    pending: Vec<Record>,
    #[serde(default)]
    stats: BTreeMap<String, RuleStats>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    canary_counts: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_feedback: Option<PendingFeedback>,
    #[serde(default)]
    unlock_requests: UnlockRequests,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct UnlockRequests {
    locked: bool,
    last_requested_at: Option<u64>,
}

impl Checkpoint {
    fn finish_feedback(&mut self, dir: &Path) -> io::Result<()> {
        if let Some(pending) = self.pending_feedback.take() {
            pending.flush(dir)?;
            save(dir, self)?;
        }
        Ok(())
    }
}

pub struct Store {
    dir: PathBuf,
    canaries: Registry,
    explanations: Explanations,
    checkpoint: Checkpoint,
    ledger: Ledger,
    write_state: WriteState,
    outputs: Outputs,
}

enum WriteState {
    Ready,
    Failed,
    Preview,
}

impl Store {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self::open_with_outputs(
            dir,
            OutputConfig::default(),
            now.as_millis().try_into().unwrap_or(u64::MAX),
        )
    }

    pub fn open_with_outputs(dir: &Path, config: OutputConfig, now: u64) -> io::Result<Self> {
        let canaries = Registry::load(dir)?;
        let mut checkpoint = load_checkpoint(dir)?;
        let mut ledger = Ledger::open(dir, true)?;
        if ledger.last_sequence() > checkpoint.sequence {
            return Err(invalid("Sentinel state is older than its ledger"));
        }
        ledger.flush(dir, &checkpoint.pending)?;
        checkpoint.finish_feedback(dir)?;
        let mut outputs = Outputs::new(config, ledger.last_sequence());
        let explanations = match Explanations::load(dir) {
            Ok(explanations) => explanations,
            Err(error) => {
                outputs.report("read explanations", Err(error));
                Explanations::default()
            }
        };
        outputs.emit(
            dir,
            ledger.records.iter(),
            &checkpoint.engine,
            &explanations,
            now,
        );
        Ok(Self {
            dir: dir.to_path_buf(),
            canaries,
            explanations,
            checkpoint,
            ledger,
            write_state: WriteState::Ready,
            outputs,
        })
    }

    pub fn preview(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            dir: dir.to_path_buf(),
            canaries: Registry::load(dir)?,
            explanations: Explanations::load(dir).unwrap_or_default(),
            checkpoint: load_checkpoint(dir)?,
            ledger: Ledger::open(dir, false)?,
            write_state: WriteState::Preview,
            outputs: Outputs::new(OutputConfig::default(), 0),
        })
    }

    pub(crate) fn observe_keyring_lock(&mut self, locked: bool, now: u64) -> io::Result<bool> {
        self.ensure_writable()?;
        let state = &mut self.checkpoint.unlock_requests;
        if state.locked == locked {
            return Ok(false);
        }
        state.locked = locked;
        let request = locked
            && state
                .last_requested_at
                .is_none_or(|last| now.saturating_sub(last) >= UNLOCK_REQUEST_INTERVAL_MS);
        if request {
            // Reserve the request before calling the daemon. A lost reply can still mean
            // the daemon accepted it.
            state.last_requested_at = Some(now);
        }
        self.write_state = WriteState::Failed;
        save(&self.dir, &self.checkpoint)?;
        self.write_state = WriteState::Ready;
        Ok(request)
    }

    pub fn engine(&self) -> &Engine {
        &self.checkpoint.engine
    }

    pub fn explanation(&self, item: &Item) -> Option<&Explanation> {
        self.explanations.get(item)
    }

    pub fn attach(
        &mut self,
        id: &str,
        input: &str,
        now: u64,
        dry_run: bool,
    ) -> Result<(), AttachError> {
        let engine = self.engine();
        let item = engine
            .items()
            .find(|(item, _)| item.id == id)
            .and_then(|(item, _)| engine.active_item(&item.key, now))
            .ok_or(AttachError::UnknownItem)?;
        let explanation =
            Explanation::parse(input, item, now).map_err(AttachError::InvalidInput)?;
        if !dry_run {
            self.ensure_writable().map_err(AttachError::State)?;
            self.explanations = Explanations::replace(&self.dir, id, item.first_seen, explanation)
                .map_err(AttachError::State)?;
            self.outputs
                .refresh_feed(&self.dir, &self.checkpoint.engine, &self.explanations, now);
        }
        Ok(())
    }

    pub fn records(&self) -> &[Record] {
        &self.ledger.records
    }

    pub fn bar(&self) -> io::Result<serde_json::Value> {
        out::read_bar(&self.dir)
    }

    pub fn output_errors(&self) -> u64 {
        self.outputs.errors()
    }

    pub fn dropped_by_rate(&self) -> u64 {
        self.outputs.dropped_by_rate()
    }

    pub fn stats(&self) -> &BTreeMap<String, RuleStats> {
        &self.checkpoint.stats
    }

    pub fn canaries(&self) -> &Registry {
        &self.canaries
    }

    pub fn canary_hits(&self, entry: &Entry) -> u64 {
        self.checkpoint
            .canary_counts
            .get(&entry.sha256)
            .copied()
            .unwrap_or(0)
    }

    pub fn create_canary(&mut self, name: String, now: u64) -> io::Result<String> {
        self.ensure_writable()?;
        self.canaries.create(&self.dir, name, now)
    }

    pub fn remove_canary(&mut self, name: &str) -> io::Result<bool> {
        self.ensure_writable()?;
        self.canaries.remove(&self.dir, name)
    }

    pub fn observe_canaries(
        &mut self,
        hits: &CanaryMatches<'_>,
        now: u64,
        policy: Policy,
    ) -> io::Result<()> {
        if hits.is_empty() {
            return Ok(());
        }
        self.update_state(now, policy, |engine, _, counts, registry| {
            hits.observe(engine, counts, registry, now, policy);
        })
    }

    pub fn feedback(
        &mut self,
        id: &str,
        verdict: Feedback,
        note: &str,
        now: u64,
        policy: Policy,
        dry_run: bool,
    ) -> io::Result<bool> {
        let Some((item, _)) = self.engine().items().find(|(item, _)| item.id == id) else {
            return Ok(false);
        };
        if dry_run {
            return Ok(true);
        }
        self.ensure_writable()?;
        let feedback = FeedbackRecord {
            at: now,
            item: item.id.clone(),
            kind: item.key.kind.clone(),
            subject: item.sample.label.clone(),
            verdict,
            note: clean_with_limit(note, NOTE_CHARS),
        };
        let mut engine = self.checkpoint.engine.clone();
        engine.feedback(id, verdict, now, policy);
        let alerts = engine.due(now, policy);
        self.commit(
            engine,
            self.checkpoint.options.clone(),
            self.checkpoint.canary_counts.clone(),
            now,
            alerts,
            Some(feedback),
        )?;
        Ok(true)
    }

    pub fn write_log_evidence<'a>(
        &self,
        evidence: impl IntoIterator<Item = &'a LogEvidence>,
    ) -> io::Result<()> {
        self.ensure_writable()?;
        let mut evidence = evidence.into_iter().peekable();
        if evidence.peek().is_none() {
            return Ok(());
        }
        let path = self.dir.join(EVIDENCE);
        let (mut file, mut bytes) = open_log_segment(&path, EVIDENCE_BYTES)?;
        for record in evidence {
            let mut line = serde_json::to_vec(record)?;
            line.push(b'\n');
            if bytes.saturating_add(line.len() as u64) > EVIDENCE_BYTES {
                file.sync_data()?;
                fs::rename(&path, self.dir.join(EVIDENCE_PREVIOUS))?;
                (file, bytes) = open_log_segment(&path, EVIDENCE_BYTES)?;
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
        self.update_state(now, policy, |engine, options, _, _| change(engine, options))
    }

    fn update_state<T>(
        &mut self,
        now: u64,
        policy: Policy,
        change: impl FnOnce(&mut Engine, &mut Options, &mut BTreeMap<String, u64>, &Registry) -> T,
    ) -> io::Result<T> {
        self.ensure_writable()?;
        let mut engine = self.checkpoint.engine.clone();
        let mut options = self.checkpoint.options.clone();
        let mut canary_counts = self.checkpoint.canary_counts.clone();
        let result = change(
            &mut engine,
            &mut options,
            &mut canary_counts,
            &self.canaries,
        );
        let alerts = engine.due(now, policy);
        if engine != self.checkpoint.engine
            || options != self.checkpoint.options
            || canary_counts != self.checkpoint.canary_counts
        {
            self.commit(engine, options, canary_counts, now, alerts, None)?;
        }
        Ok(result)
    }

    fn ensure_writable(&self) -> io::Result<()> {
        match self.write_state {
            WriteState::Ready => Ok(()),
            WriteState::Failed => Err(io::Error::other("restart Sentinel to reopen its state")),
            WriteState::Preview => Err(io::Error::other("Sentinel preview is read-only")),
        }
    }

    fn commit(
        &mut self,
        engine: Engine,
        options: Options,
        canary_counts: BTreeMap<String, u64>,
        now: u64,
        alerts: Vec<Alert>,
        feedback: Option<FeedbackRecord>,
    ) -> io::Result<()> {
        self.write_state = WriteState::Failed;
        let mut sequence = self.checkpoint.sequence;
        let mut stats = self.checkpoint.stats.clone();
        let pending = alerts
            .into_iter()
            .map(|alert| {
                sequence = sequence
                    .checked_add(1)
                    .ok_or_else(|| invalid("Sentinel ledger sequence exhausted"))?;
                if matches!(alert.transition, Transition::New | Transition::Worsening) {
                    let rule = stats.entry(alert.item.key.kind.clone()).or_default();
                    rule.sent = rule.sent.saturating_add(1);
                }
                Ok(Record {
                    sequence,
                    at: now,
                    recipients: Vec::new(),
                    disposition: Disposition::WouldPublish,
                    alert,
                })
            })
            .collect::<io::Result<_>>()?;
        let pending_feedback = if let Some(feedback) = feedback {
            let rule = stats.entry(feedback.kind.clone()).or_default();
            let count = match feedback.verdict {
                Feedback::Resolved => &mut rule.resolved,
                Feedback::Wrong => &mut rule.wrong,
            };
            *count = count.saturating_add(1);
            Some(PendingFeedback::prepare(&self.dir, feedback)?)
        } else {
            None
        };
        let mut checkpoint = Checkpoint {
            engine,
            options,
            sequence,
            pending,
            stats,
            canary_counts,
            pending_feedback,
            unlock_requests: self.checkpoint.unlock_requests,
        };
        // Save the baseline and records together. On reopen, append only sequences missing
        // from the ledger, including any record interrupted while its line was being written.
        save(&self.dir, &checkpoint)?;
        self.ledger.flush(&self.dir, &checkpoint.pending)?;
        checkpoint.finish_feedback(&self.dir)?;
        self.checkpoint = checkpoint;
        self.write_state = WriteState::Ready;
        // Keep all records from this commit, even if a large batch rotated both ledger
        // segments. Retained older records give the spool a chance to repair a failed write.
        let pending = &self.checkpoint.pending;
        let records = self
            .ledger
            .records
            .iter()
            .take_while(|record| {
                pending
                    .first()
                    .is_none_or(|first| record.sequence < first.sequence)
            })
            .chain(pending);
        self.outputs.emit(
            &self.dir,
            records,
            &self.checkpoint.engine,
            &self.explanations,
            now,
        );
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct PendingFeedback {
    offset: u64,
    record: FeedbackRecord,
}

impl PendingFeedback {
    fn prepare(dir: &Path, record: FeedbackRecord) -> io::Result<Self> {
        let path = dir.join(FEEDBACK);
        let (file, mut offset) = open_log_segment(&path, FEEDBACK_BYTES)?;
        let bytes = feedback_line(&record)?.len() as u64;
        if offset.saturating_add(bytes) > FEEDBACK_BYTES {
            file.sync_data()?;
            fs::rename(&path, dir.join(FEEDBACK_PREVIOUS))?;
            File::open(dir)?.sync_all()?;
            offset = 0;
        }
        Ok(Self { offset, record })
    }

    fn flush(&self, dir: &Path) -> io::Result<()> {
        let (mut file, bytes) = open_private_log(&dir.join(FEEDBACK))?;
        let line = feedback_line(&self.record)?;
        let written = bytes
            .checked_sub(self.offset)
            .filter(|written| *written <= line.len() as u64 && bytes <= FEEDBACK_BYTES)
            .ok_or_else(|| invalid("Sentinel feedback log is out of sync"))?
            as usize;
        let mut prefix = vec![0; written];
        file.read_exact_at(&mut prefix, self.offset)?;
        if prefix != line[..written] {
            return Err(invalid(
                "Sentinel feedback log does not match its checkpoint",
            ));
        }
        // The checkpoint records the offset before the append. A restart can finish the same
        // line whether the previous write appended none, some or all of its bytes.
        file.write_all(&line[written..])?;
        file.sync_data()?;
        File::open(dir)?.sync_all()
    }
}

fn feedback_line(record: &FeedbackRecord) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    if line.len() as u64 > FEEDBACK_BYTES {
        return Err(invalid("Sentinel feedback record exceeds its segment size"));
    }
    Ok(line)
}

fn open_private_log(path: &Path) -> io::Result<(File, u64)> {
    let file = File::from(rustix::fs::open(
        path,
        OFlags::RDWR | OFlags::APPEND | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid(format!(
            "{} must be a private regular file",
            path.display()
        )));
    }
    Ok((file, meta.len()))
}

fn open_log_segment(path: &Path, limit: u64) -> io::Result<(File, u64)> {
    let (file, mut bytes) = open_private_log(path)?;
    if bytes != 0 && bytes < limit {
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
    fn open(dir: &Path, repair: bool) -> io::Result<Self> {
        let mut records = Vec::new();
        read_segment(&dir.join(PREVIOUS), false, false, &mut records)?;
        let active_start = records.len();
        let active_bytes = read_segment(&dir.join(ACTIVE), true, repair, &mut records)?;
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
            let mut file = open_private_append(&path)?;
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

fn read_segment(
    path: &Path,
    active: bool,
    repair: bool,
    records: &mut Vec<Record>,
) -> io::Result<u64> {
    let Some(mut file) = open_existing(path, repair)? else {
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
        if repair {
            file.set_len(complete as u64)?;
            file.sync_data()?;
        }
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

fn open_private_append(path: &Path) -> io::Result<File> {
    let file = match rustix::fs::open(
        path,
        OFlags::WRONLY
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::LOOP) => {
            return Err(invalid(format!(
                "{} must be a private regular file",
                path.display()
            )));
        }
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid(format!(
            "{} must be a private regular file",
            path.display()
        )));
    }
    Ok(file)
}

fn open_existing(path: &Path, write: bool) -> io::Result<Option<File>> {
    let flags = if write { OFlags::RDWR } else { OFlags::RDONLY }
        | OFlags::NOFOLLOW
        | OFlags::NONBLOCK
        | OFlags::CLOEXEC;
    let file = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(rustix::io::Errno::LOOP) => {
            return Err(invalid(format!(
                "{} must be a private regular file",
                path.display()
            )));
        }
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid(format!(
            "{} must be a private regular file",
            path.display()
        )));
    }
    Ok(Some(file))
}

fn load_checkpoint(dir: &Path) -> io::Result<Checkpoint> {
    match open_existing(&dir.join(CHECKPOINT), false)? {
        Some(file) => Ok(serde_json::from_reader(io::BufReader::new(file))?),
        None => Ok(Checkpoint::default()),
    }
}

fn invalid(detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail.into())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::delta::{Key, Reading, Sample, Severity, Subject};

    #[test]
    fn ledger_flush_and_open_existing_refuse_symlinks_and_group_readable_files() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        fs::write(&target, b"").unwrap();
        symlink(&target, dir.path().join(ACTIVE)).unwrap();

        let err = open_existing(&dir.path().join(ACTIVE), false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let mut ledger = Ledger {
            records: Vec::new(),
            active_start: 0,
            active_bytes: 0,
        };
        let record = Record {
            sequence: 1,
            at: 100,
            recipients: Vec::new(),
            disposition: Disposition::WouldPublish,
            alert: Alert {
                transition: Transition::New,
                item: Item {
                    id: "crash_loop:1".into(),
                    key: Key {
                        kind: "crash_loop".into(),
                        subject: Subject::App(1),
                    },
                    first_seen: 100,
                    last_seen: 100,
                    sample: Sample {
                        label: "worker".into(),
                        severity: Severity::Warning,
                        value: Reading::Value(1),
                        evidence_ids: vec!["event:1".into()],
                        detail: None,
                    },
                },
            },
        };
        assert!(ledger
            .flush(dir.path(), std::slice::from_ref(&record))
            .is_err());
        assert!(fs::read(&target).unwrap().is_empty());

        fs::remove_file(dir.path().join(ACTIVE)).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o640)
            .open(dir.path().join(ACTIVE))
            .unwrap();
        assert!(ledger.flush(dir.path(), &[record]).is_err());
    }
}
