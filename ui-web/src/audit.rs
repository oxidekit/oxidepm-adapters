//! Local audit for confirmed web actions and best-effort daemon notes.

use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oxidepm_time::Timestamp;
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
    Planned,
    Refused,
    Succeeded,
    Failed,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Authorized => "authorized",
            Self::Planned => "planned",
            Self::Refused => "refused",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy)]
pub struct ControlEvent {
    pub action: &'static str,
    pub app: Option<u32>,
    pub dry_run: Option<bool>,
}

#[derive(Clone, Copy)]
enum Event {
    Inbox(Route),
    Control(ControlEvent),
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
        self.record_event_async(Event::Inbox(route), outcome, reason)
            .await
    }

    pub async fn record_control(
        self: &Arc<Self>,
        control: ControlEvent,
        outcome: Outcome,
        reason: &'static str,
    ) -> bool {
        self.record_event_async(Event::Control(control), outcome, reason)
            .await
    }

    async fn record_event_async(
        self: &Arc<Self>,
        event: Event,
        outcome: Outcome,
        reason: &'static str,
    ) -> bool {
        let audit = self.clone();
        match tokio::task::spawn_blocking(move || audit.record_event(event, outcome, reason)).await
        {
            Ok(recorded) => recorded,
            Err(_) => {
                diagnostic(event);
                false
            }
        }
    }

    /// Call from a blocking thread. The local record is synced before returning.
    pub fn record(&self, route: Route, outcome: Outcome, reason: &'static str) -> bool {
        self.record_event(Event::Inbox(route), outcome, reason)
    }

    fn record_event(&self, event: Event, outcome: Outcome, reason: &'static str) -> bool {
        let outcome = outcome.name();
        let at = Timestamp::now();
        let (line, subject) = match event {
            Event::Inbox(route) => (
                json!({"at": at, "route": route.name(), "outcome": outcome, "reason": reason}),
                format!("web inbox {}", route.name()),
            ),
            Event::Control(control) => (
                json!({
                    "at": at, "action": control.action, "app": control.app,
                    "dry_run": control.dry_run, "outcome": outcome, "reason": reason,
                }),
                format!(
                    "web control {} app {}",
                    control.action,
                    control
                        .app
                        .map_or_else(|| "unknown".into(), |app| app.to_string())
                ),
            ),
        };
        let recorded = self.write(&line).is_ok();
        if !recorded {
            diagnostic(event);
        }
        if self.limiter.take() {
            let daemon = self.daemon.clone();
            let note = if recorded {
                format!("{subject} {outcome} {reason}")
            } else {
                format!("{subject} failed E_AUDIT_UNAVAILABLE")
            };
            tokio::spawn(async move {
                let _ = tokio::time::timeout(MIRROR_TIMEOUT, daemon.audit_note(note)).await;
            });
        }
        recorded
    }

    fn write(&self, event: &serde_json::Value) -> io::Result<()> {
        let _lock = self.file_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut line = serde_json::to_vec(event)?;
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

fn diagnostic(event: Event) {
    match event {
        Event::Inbox(_) => eprintln!("ui-web: could not record inbox audit"),
        Event::Control(_) => eprintln!("ui-web: could not record control audit"),
    }
}
