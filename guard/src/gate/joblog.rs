use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use oxidepm_time::Timestamp;
use serde::Serialize;

use super::{Outcome, Ticket, TicketState};

/// Appends finished attempts to the job history. Use one writer per state directory.
#[derive(Debug)]
pub struct JobLog {
    state_dir: PathBuf,
    max_bytes: i64,
}

#[derive(Serialize)]
struct Record<'a> {
    id: &'a str,
    project: &'a str,
    class: &'a str,
    label: &'a str,
    weight: u32,
    tags: &'a [String],
    queued_at: Timestamp,
    granted_at: Option<Timestamp>,
    finished_at: Timestamp,
    queue_wait_ms: i64,
    wall_ms: i64,
    exit_code: Option<i32>,
    outcome: Outcome,
    log_path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt_log_paths: Option<Vec<Option<&'a str>>>,
}

impl JobLog {
    pub fn new(state_dir: &Path, max_bytes: i64) -> Self {
        Self {
            state_dir: state_dir.to_owned(),
            max_bytes,
        }
    }

    /// Append one finished ticket. The job's log path is recorded as text.
    pub fn append(&self, ticket: &Ticket) -> io::Result<()> {
        let (TicketState::Done, Some(finished_at), Some(outcome)) =
            (ticket.state, ticket.finished_at, ticket.outcome)
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "job record needs a finished ticket",
            ));
        };
        if self.max_bytes < 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "job log size must be positive",
            ));
        }
        let started = ticket.granted_at.unwrap_or(finished_at);
        let record = Record {
            id: &ticket.id,
            project: &ticket.project,
            class: &ticket.class,
            label: &ticket.label,
            weight: ticket.weight,
            tags: &ticket.tags,
            queued_at: ticket.created_at,
            granted_at: ticket.granted_at,
            finished_at,
            queue_wait_ms: i64::try_from((started - ticket.created_at).as_millis().max(0))
                .unwrap_or(i64::MAX),
            wall_ms: i64::try_from((finished_at - started).as_millis().max(0)).unwrap_or(i64::MAX),
            exit_code: ticket.exit_code,
            outcome,
            log_path: ticket.log_path.as_deref(),
            job_id: ticket.job_id.as_deref(),
            attempt: ticket.job_id.as_ref().map(|_| ticket.attempt),
            attempt_log_paths: (outcome == Outcome::RetryCap).then(|| {
                ticket
                    .earlier_logs
                    .iter()
                    .chain(std::iter::once(&ticket.log_path))
                    .map(Option::as_deref)
                    .collect()
            }),
        };
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');

        let path = self.state_dir.join("jobs.jsonl");
        let (mut file, mut length) = open_log(&path)?;
        if !recover_tail(&file, &mut length, &line)? {
            if length != 0 && length.saturating_add(line.len() as u64) > self.max_bytes as u64 {
                fs::rename(&path, self.state_dir.join("jobs.jsonl.1"))?;
                (file, length) = open_log(&path)?;
            }
            if let Err(error) = file.write_all(&line) {
                // Keep a short write from joining the next record to a partial line.
                file.set_len(length)?;
                return Err(error);
            }
        }
        file.sync_data()?;
        File::open(&self.state_dir)?.sync_all()?;
        Ok(())
    }
}

/// A restart can find a short write or a complete record awaiting acknowledgement.
/// Only the first pending record could already be present, at the end of this file.
fn recover_tail(file: &File, length: &mut u64, line: &[u8]) -> io::Result<bool> {
    let count = (*length).min(line.len() as u64 + 1) as usize;
    let offset = *length - count as u64;
    let mut tail = vec![0; count];
    file.read_exact_at(&mut tail, offset)?;
    if tail.last().is_some_and(|byte| *byte != b'\n') {
        let end = match tail.iter().rposition(|byte| *byte == b'\n') {
            Some(index) => offset + index as u64 + 1,
            None if offset == 0 => 0,
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "job log ends with an unexpected partial record",
                ));
            }
        };
        file.set_len(end)?;
        *length = end;
        return Ok(false);
    }
    Ok(tail
        .strip_suffix(line)
        .is_some_and(|prefix| prefix.last() == Some(&b'\n') || (prefix.is_empty() && offset == 0)))
}

fn open_log(path: &Path) -> io::Result<(File, u64)> {
    let file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "job log must be a regular file with owner-only permissions",
        ));
    }
    Ok((file, metadata.len()))
}
