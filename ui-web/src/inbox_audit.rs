//! Local audit for inbox writes and a best-effort daemon note.

use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use rustix::fd::OwnedFd;
use rustix::fs::{self, AtFlags, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde_json::json;

use crate::daemon::{Daemon, Limiter};
use crate::sources::{self, Sources, SAFE_OPEN};

const MAX_BYTES: u64 = 1024 * 1024;
const ACTIVE: &str = "audit.jsonl";
const PREVIOUS: &str = "audit.jsonl.1";
const MIRROR_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
pub enum Route {
    Confirm,
    Answer,
    AcceptDefault,
}

impl Route {
    pub const CONFIRM_PATH: &str = "/api/confirm";
    pub const ANSWER_PATH: &str = "/api/questions/:id/answer";
    pub const DEFAULT_PATH: &str = "/api/questions/:id/accept-default";

    pub fn from_match(path: &str) -> Option<Self> {
        match path {
            Self::CONFIRM_PATH => Some(Self::Confirm),
            Self::ANSWER_PATH => Some(Self::Answer),
            Self::DEFAULT_PATH => Some(Self::AcceptDefault),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Answer => "answer",
            Self::AcceptDefault => "accept-default",
        }
    }
}

#[derive(Clone, Copy)]
pub enum Outcome {
    Authorized,
    Refused,
    Succeeded,
    Failed,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Authorized => "authorized",
            Self::Refused => "refused",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

pub struct Audit {
    sources: Sources,
    file_lock: Mutex<()>,
    daemon: Arc<dyn Daemon>,
    limiter: Arc<Limiter>,
}

impl Audit {
    pub fn new(sources: Sources, daemon: Arc<dyn Daemon>, limiter: Arc<Limiter>) -> Self {
        Self {
            sources,
            file_lock: Mutex::new(()),
            daemon,
            limiter,
        }
    }

    pub async fn record_async(
        self: &Arc<Self>,
        route: Route,
        outcome: Outcome,
        reason: &'static str,
    ) -> bool {
        let audit = self.clone();
        match tokio::task::spawn_blocking(move || audit.record(route, outcome, reason)).await {
            Ok(recorded) => recorded,
            Err(_) => {
                diagnostic();
                false
            }
        }
    }

    /// Call from a blocking thread. The local record is synced before returning.
    pub fn record(&self, route: Route, outcome: Outcome, reason: &'static str) -> bool {
        let route = route.name();
        let outcome = outcome.name();
        let recorded = self.write(route, outcome, reason).is_ok();
        if !recorded {
            diagnostic();
        }
        if self.limiter.take() {
            let daemon = self.daemon.clone();
            let note = if recorded {
                format!("web inbox {route} {outcome} {reason}")
            } else {
                format!("web inbox {route} failed E_AUDIT_UNAVAILABLE")
            };
            tokio::spawn(async move {
                let _ = tokio::time::timeout(MIRROR_TIMEOUT, daemon.audit_note(note)).await;
            });
        }
        recorded
    }

    fn write(&self, route: &str, outcome: &str, reason: &str) -> io::Result<()> {
        let _lock = self.file_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut line = serde_json::to_vec(&json!({
            "at": Utc::now(),
            "route": route,
            "outcome": outcome,
            "reason": reason,
        }))?;
        line.push(b'\n');

        let dir = self.sources.checked_state()?;
        let (mut file, size) = open_audit(&dir)?;
        if size.saturating_add(line.len() as u64) > MAX_BYTES {
            match fs::statat(&dir, PREVIOUS, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => check_audit(&stat)?,
                Err(Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
            fs::renameat(&dir, ACTIVE, &dir, PREVIOUS)?;
            (file, _) = open_audit(&dir)?;
        }
        file.write_all(&line)?;
        file.sync_all()?;
        fs::fsync(&dir)?;
        Ok(())
    }
}

fn open_audit(dir: &OwnedFd) -> io::Result<(File, u64)> {
    let mode = Mode::RUSR | Mode::WUSR;
    let fd = fs::openat(
        dir,
        ACTIVE,
        SAFE_OPEN | OFlags::RDWR | OFlags::APPEND | OFlags::CREATE,
        mode,
    )?;
    let stat = fs::fstat(&fd)?;
    check_audit(&stat)?;
    let size = u64::try_from(stat.st_size).map_err(|_| Errno::INVAL)?;
    let file = File::from(fd);
    if size > 0 {
        let mut last = [0];
        file.read_exact_at(&mut last, size - 1)?;
        if last[0] != b'\n' {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok((file, size))
}

fn check_audit(stat: &Stat) -> io::Result<()> {
    if sources::single_regular(stat) && stat.st_mode & 0o7777 == 0o600 {
        Ok(())
    } else {
        Err(Errno::ACCESS.into())
    }
}

fn diagnostic() {
    eprintln!("ui-web: could not record inbox audit");
}
