use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{Outcome, Ticket, TicketState};

/// Appends terminal changes to the job history. Use one writer per state directory.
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
    queued_at: DateTime<Utc>,
    granted_at: Option<DateTime<Utc>>,
    finished_at: DateTime<Utc>,
    queue_wait_ms: i64,
    wall_ms: i64,
    exit_code: Option<i32>,
    outcome: Outcome,
    log_path: Option<&'a str>,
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
            queue_wait_ms: (started - ticket.created_at).num_milliseconds().max(0),
            wall_ms: (finished_at - started).num_milliseconds().max(0),
            exit_code: ticket.exit_code,
            outcome,
            log_path: ticket.log_path.as_deref(),
        };
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');

        let path = self.state_dir.join("jobs.jsonl");
        let (mut file, mut length) = open_log(&path)?;
        if length != 0 && length.saturating_add(line.len() as u64) > self.max_bytes as u64 {
            fs::rename(&path, self.state_dir.join("jobs.jsonl.1"))?;
            (file, length) = open_log(&path)?;
        }
        if let Err(error) = file.write_all(&line) {
            // Keep a short write from joining the next record to a partial line.
            file.set_len(length)?;
            return Err(error);
        }
        Ok(())
    }
}

fn open_log(path: &Path) -> io::Result<(File, u64)> {
    let file = OpenOptions::new()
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
