//! Admission for commands that run Unreal's build tools or a commandlet.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oxidepm_adapter_sdk::Output;
use serde::{Deserialize, Serialize};

use crate::flags::Kind;
use crate::mutex::{engine_id, EngineLock, LOCK_DIR};
use crate::result::RunResult;
use crate::run::{self, Refused, Request};

const POLL: Duration = Duration::from_millis(100);
const NOTICE_INTERVAL: Duration = Duration::from_secs(10);
const SHUTTING_DOWN: &str = "adapter is shutting down";

pub struct GateOpts {
    pub slots: u8,
    pub max_load: f64,
    pub min_mem_gib: f64,
    pub min_swap_gib: f64,
    pub wait: Duration,
    pub retries: u8,
    /// A shared end time for admission, execution and conflict retries.
    deadline: Option<Instant>,
    backoff_ms: [u64; 5],
}

impl Default for GateOpts {
    fn default() -> Self {
        Self {
            slots: 1,
            max_load: 0.0,
            min_mem_gib: 0.0,
            min_swap_gib: 0.0,
            wait: Duration::from_secs(1800),
            retries: 5,
            deadline: None,
            backoff_ms: [5000, 10000, 20000, 40000, 60000],
        }
    }
}

impl GateOpts {
    pub fn until(deadline: Instant) -> Self {
        Self {
            deadline: Some(deadline),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailKind {
    Conflict,
    Build,
    Timeout,
    Wait,
}

#[derive(Debug, Serialize)]
pub struct GatedResult {
    #[serde(flatten)]
    pub run: RunResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fail_kind: Option<FailKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub waits: Vec<Wait>,
    pub attempts: Vec<Attempt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<GatePlan>,
}

impl From<RunResult> for GatedResult {
    fn from(run: RunResult) -> Self {
        let fail_kind = if run.stopped {
            Some(FailKind::Wait)
        } else if run.timed_out {
            Some(FailKind::Timeout)
        } else if !run.ok {
            Some(FailKind::Build)
        } else {
            None
        };
        let error = run.stopped.then(|| SHUTTING_DOWN.to_owned());
        Self {
            run,
            fail_kind,
            error,
            waits: Vec::new(),
            attempts: Vec::new(),
            gate: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Wait {
    pub reason: &'static str,
    pub secs: f64,
}

#[derive(Debug, Serialize)]
pub struct Attempt {
    pub number: usize,
    pub log: String,
    pub ended_at: f64,
}

#[derive(Debug, Serialize)]
pub struct GatePlan {
    pub engine_lock: PathBuf,
    pub heavy_slots: Vec<PathBuf>,
    pub wait_secs: u64,
    pub retries: u8,
    pub max_load: f64,
    pub min_mem_gib: f64,
    pub min_swap_gib: f64,
}

trait ProcReader {
    fn read(&self, path: &str) -> io::Result<String>;
}

struct LinuxProc;

impl ProcReader for LinuxProc {
    fn read(&self, path: &str) -> io::Result<String> {
        fs::read_to_string(path)
    }
}

struct Pending {
    reason: &'static str,
    detail: String,
}

impl Pending {
    fn with_detail(reason: &'static str, detail: String) -> Self {
        Self { reason, detail }
    }
}

enum Check<T> {
    Ready(T),
    Pending(Pending),
}

enum WaitError {
    Limit(&'static str),
    Deadline,
    Stopped,
    Refused(Refused),
}

impl From<Refused> for WaitError {
    fn from(error: Refused) -> Self {
        Self::Refused(error)
    }
}

struct Waiter<'a> {
    remaining: Duration,
    deadline: Option<Instant>,
    waits: Vec<Wait>,
    stop: &'a AtomicBool,
    progress: &'a dyn Fn(&str),
}

struct ActiveWait {
    index: usize,
    started: Instant,
    last_poll: Instant,
}

impl Waiter<'_> {
    fn time_left(&self) -> Duration {
        self.deadline.map_or(Duration::MAX, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        })
    }

    fn until<T>(
        &mut self,
        poll: Duration,
        mut check: impl FnMut() -> Result<Check<T>, Refused>,
    ) -> Result<T, WaitError> {
        let mut active: Option<ActiveWait> = None;
        let first_wait = self.waits.len();
        let mut next_notice = Instant::now();
        loop {
            let now = Instant::now();
            if let Some(active) = &mut active {
                let elapsed = now.duration_since(active.last_poll).min(self.remaining);
                self.remaining -= elapsed;
                self.waits[active.index].secs += elapsed.as_secs_f64();
                active.last_poll = now;
            }
            if self.stop.load(Ordering::Relaxed) {
                return Err(WaitError::Stopped);
            }
            if self.time_left().is_zero() {
                return Err(WaitError::Deadline);
            }
            if let Some(active) = &active {
                if self.remaining.is_zero() {
                    return Err(WaitError::Limit(self.waits[active.index].reason));
                }
            }
            let pending = match check()? {
                Check::Ready(value) => return Ok(value),
                Check::Pending(pending) => pending,
            };
            let current = active
                .filter(|active| self.waits[active.index].reason == pending.reason)
                .unwrap_or_else(|| {
                    // Resource readings can alternate while blocked. Count time spent on each
                    // reason in this phase without growing the reply on every poll.
                    let index = self.waits[first_wait..]
                        .iter()
                        .position(|wait| wait.reason == pending.reason)
                        .map(|offset| first_wait + offset)
                        .unwrap_or_else(|| {
                            let index = self.waits.len();
                            self.waits.push(Wait {
                                reason: pending.reason,
                                secs: 0.0,
                            });
                            index
                        });
                    ActiveWait {
                        index,
                        started: now,
                        last_poll: now,
                    }
                });
            if now >= next_notice {
                let reason = match pending.reason {
                    "engine busy" => format!(
                        "engine busy (held by another job, {} s)",
                        now.duration_since(current.started).as_secs()
                    ),
                    _ => pending.detail,
                };
                (self.progress)(&format!("unreal: waiting: {reason}\n"));
                next_notice = now + NOTICE_INTERVAL;
            }
            active = Some(current);
            thread::sleep(poll.min(self.remaining).min(self.time_left()));
        }
    }
}

fn pending<T>(reason: &'static str) -> Check<T> {
    Check::Pending(Pending::with_detail(reason, reason.to_owned()))
}

fn proc_text(proc: &dyn ProcReader, path: &str) -> Result<String, Refused> {
    proc.read(path)
        .map_err(|error| Refused(format!("cannot read {path}: {error}")))
}

fn check_load(proc: &dyn ProcReader, opts: &GateOpts) -> Result<Check<()>, Refused> {
    if opts.max_load > 0.0 {
        let text = proc_text(proc, "/proc/loadavg")?;
        let load = text
            .split_whitespace()
            .next()
            .and_then(|field| field.parse::<f64>().ok())
            .filter(|load| load.is_finite() && *load >= 0.0)
            .ok_or_else(|| Refused("cannot read one-minute load from /proc/loadavg".into()))?;
        if load > opts.max_load {
            return Ok(Check::Pending(Pending::with_detail(
                "machine load",
                format!("machine load {load:.1} above {}", opts.max_load),
            )));
        }
    }
    if opts.min_mem_gib > 0.0 || opts.min_swap_gib > 0.0 {
        let text = proc_text(proc, "/proc/meminfo")?;
        for (field, reason, limit) in [
            ("MemAvailable:", "available memory", opts.min_mem_gib),
            ("SwapFree:", "free swap", opts.min_swap_gib),
        ] {
            if limit == 0.0 {
                continue;
            }
            let gib = text
                .lines()
                .find_map(|line| {
                    let mut words = line.split_whitespace();
                    if words.next()? != field {
                        return None;
                    }
                    let kib = words.next()?.parse::<u64>().ok()?;
                    (words.next()? == "kB").then_some(kib as f64 / 1_048_576.0)
                })
                .ok_or_else(|| Refused(format!("cannot read {field} from /proc/meminfo")))?;
            if gib < limit {
                return Ok(Check::Pending(Pending::with_detail(
                    reason,
                    format!("{reason} {gib:.2} GiB below {limit} GiB"),
                )));
            }
        }
    }
    Ok(Check::Ready(()))
}

fn acquire(
    req: &Request,
    opts: &GateOpts,
    id: &str,
    waiter: &mut Waiter<'_>,
    proc: &dyn ProcReader,
) -> Result<(EngineLock, EngineLock), WaitError> {
    let slot = waiter.until(POLL, || {
        let lock = EngineLock::try_slot(&req.state, opts.slots)
            .map_err(|error| Refused(format!("cannot lock a heavy slot: {error}")))?;
        Ok(lock.map_or_else(|| pending("heavy slot busy"), Check::Ready))
    })?;
    let engine = waiter.until(POLL, || {
        let lock = EngineLock::try_acquire(&req.state, id)
            .map_err(|error| Refused(format!("cannot lock the engine: {error}")))?;
        Ok(lock.map_or_else(|| pending("engine busy"), Check::Ready))
    })?;
    waiter.until(POLL, || check_load(proc, opts))?;
    Ok((slot, engine))
}

pub fn run_gated(
    req: &Request,
    opts: &GateOpts,
    out: &Output,
    stop: &AtomicBool,
) -> Result<GatedResult, Refused> {
    run_with_proc(req, opts, stop, &LinuxProc, &|line| out.stderr(line))
}

fn run_with_proc(
    req: &Request,
    opts: &GateOpts,
    stop: &AtomicBool,
    proc: &dyn ProcReader,
    progress: &dyn Fn(&str),
) -> Result<GatedResult, Refused> {
    let preview = run::run(
        &Request {
            dry_run: true,
            ..req.clone()
        },
        stop,
    )?;
    let engine = req.engine.as_ref().expect("the engine was validated");
    let id = engine_id(engine).map_err(|error| Refused(format!("engine directory: {error}")))?;
    if req.dry_run {
        let dir = req.state.join(LOCK_DIR);
        let mut result = GatedResult::from(preview);
        result.gate = Some(GatePlan {
            engine_lock: dir.join(format!("{id}.lock")),
            heavy_slots: (0..opts.slots)
                .map(|n| dir.join(format!("heavy-{n}.lock")))
                .collect(),
            wait_secs: opts.wait.as_secs(),
            retries: opts.retries,
            max_load: opts.max_load,
            min_mem_gib: opts.min_mem_gib,
            min_swap_gib: opts.min_swap_gib,
        });
        return Ok(result);
    }

    let mut waiter = Waiter {
        remaining: opts.wait,
        deadline: opts.deadline,
        waits: Vec::new(),
        stop,
        progress,
    };
    let _locks = match acquire(req, opts, &id, &mut waiter, proc) {
        Ok(locks) => locks,
        Err(error) => {
            let error = match error {
                WaitError::Deadline => {
                    let mut result = deadline_result(preview);
                    result.waits = waiter.waits;
                    return Ok(result);
                }
                WaitError::Limit(reason) => format!("waited {} s: {reason}", opts.wait.as_secs()),
                WaitError::Stopped => SHUTTING_DOWN.into(),
                WaitError::Refused(error) => return Err(error),
            };
            let mut result = GatedResult::from(preview);
            result.run.ok = false;
            result.run.dry_run = false;
            result.run.log.clear();
            result.fail_kind = Some(FailKind::Wait);
            result.error = Some(error);
            result.waits = waiter.waits;
            return Ok(result);
        }
    };
    run_attempts(req, opts, &id, waiter, preview)
}

fn deadline_result(mut run: RunResult) -> GatedResult {
    run.dry_run = false;
    run.ok = false;
    run.timed_out = true;
    GatedResult::from(run)
}

fn run_attempts(
    req: &Request,
    opts: &GateOpts,
    id: &str,
    mut waiter: Waiter<'_>,
    mut previous: RunResult,
) -> Result<GatedResult, Refused> {
    let mut attempts = Vec::new();
    loop {
        let timeout = req.timeout.min(waiter.time_left());
        if timeout.is_zero() {
            if attempts.is_empty() {
                previous.log.clear();
            }
            let mut result = deadline_result(previous);
            result.waits = waiter.waits;
            result.attempts = attempts;
            return Ok(result);
        }
        let mut run = run::run(
            &Request {
                timeout,
                ..req.clone()
            },
            waiter.stop,
        )?;
        let ended_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let attempt = attempts.len();
        attempts.push(Attempt {
            number: attempt + 1,
            log: run.log.clone(),
            ended_at,
        });

        let conflict = !run.timed_out
            && !run.stopped
            && (run.parsed.conflicting_instance
                || (req.kind == Kind::Ubt && run.exit_code == Some(10)));
        if conflict {
            run.ok = false;
            run.parsed.conflicting_instance = true;
        }
        let mut result = GatedResult::from(run);
        if conflict {
            let hash = result.run.parsed.mutex_hash.as_deref().unwrap_or(id);
            result.fail_kind = Some(FailKind::Conflict);
            result.error = Some(format!(
                "conflicting instance: another UnrealBuildTool is running for this engine (mutex {})",
                &hash[..8]
            ));
            let delay =
                Duration::from_millis(opts.backoff_ms[attempt.min(opts.backoff_ms.len() - 1)]);
            if attempt < usize::from(opts.retries) && delay < waiter.remaining {
                let until = Instant::now() + delay;
                match waiter.until(POLL.min(delay), || {
                    if Instant::now() >= until {
                        return Ok(Check::Ready(()));
                    }
                    Ok(Check::Pending(Pending::with_detail(
                        "conflicting instance",
                        format!("conflicting instance (retry in {delay:?})"),
                    )))
                }) {
                    Ok(()) => {
                        previous = result.run;
                        continue;
                    }
                    Err(WaitError::Limit(_)) => {}
                    Err(WaitError::Deadline) => result = deadline_result(result.run),
                    Err(WaitError::Stopped) => {
                        result.fail_kind = Some(FailKind::Wait);
                        result.error = Some(SHUTTING_DOWN.into());
                    }
                    Err(WaitError::Refused(error)) => return Err(error),
                }
            }
        }
        result.attempts = attempts;
        result.waits = waiter.waits;
        return Ok(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    struct Readings(RefCell<VecDeque<(&'static str, &'static str)>>);

    impl ProcReader for Readings {
        fn read(&self, path: &str) -> io::Result<String> {
            let (expected, sample) = self.0.borrow_mut().pop_front().expect("unexpected read");
            assert_eq!(path, expected);
            Ok(sample.to_owned())
        }
    }

    fn request(root: &Path, fixture_env: &str) -> Request {
        let engine = root.join("engine");
        let program = run::engine_program(&engine, crate::flags::Kind::Ubt).unwrap();
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-ubt");
        fs::write(
            &program,
            format!(
                "#!/bin/sh\n{fixture_env}\nexec \"{}\" \"$@\"\n",
                fake.display()
            ),
        )
        .unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.join("Sample.uproject"), "{}").unwrap();
        Request {
            kind: crate::flags::Kind::Ubt,
            cwd: root.to_owned(),
            state: root.to_owned(),
            engine: Some(engine),
            exe: None,
            project: Some("Sample.uproject".into()),
            work: "work".into(),
            timeout: Duration::from_secs(10),
            target: None,
            platform: "Linux".into(),
            config: "Development".into(),
            commandlet: None,
            engine_version: Some("5.5".into()),
            extra: Vec::new(),
            dry_run: false,
            project_run: None,
        }
    }

    #[test]
    fn the_load_gate_rechecks_load_memory_and_swap() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), "");
        let proc = Readings(RefCell::new(VecDeque::from([
            ("/proc/loadavg", "41.2 5.0 3.0"),
            ("/proc/loadavg", "30.0 5.0 3.0"),
            ("/proc/meminfo", "MemAvailable: 512 kB\nSwapFree: 0 kB"),
            ("/proc/loadavg", "30.0 5.0 3.0"),
            ("/proc/meminfo", "MemAvailable: 1048576 kB\nSwapFree: 0 kB"),
            ("/proc/loadavg", "30.0 5.0 3.0"),
            (
                "/proc/meminfo",
                "MemAvailable: 1048576 kB\nSwapFree: 1048576 kB",
            ),
        ])));
        let opts = GateOpts {
            max_load: 30.0,
            min_mem_gib: 1.0,
            min_swap_gib: 1.0,
            ..GateOpts::default()
        };
        let notices = RefCell::new(Vec::new());
        let result = run_with_proc(&req, &opts, &AtomicBool::new(false), &proc, &|line| {
            notices.borrow_mut().push(line.to_owned());
        })
        .unwrap();
        assert!(result.run.ok);
        assert!(proc.0.borrow().is_empty());
        assert_eq!(
            result
                .waits
                .iter()
                .map(|wait| wait.reason)
                .collect::<Vec<_>>(),
            ["machine load", "available memory", "free swap"]
        );
        assert!(result.waits.iter().all(|wait| wait.secs > 0.0));
        assert_eq!(
            notices.borrow()[0],
            "unreal: waiting: machine load 41.2 above 30\n"
        );
    }

    #[test]
    fn stopping_a_wait_releases_the_slot_and_engine() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), "");
        let proc = Readings(RefCell::new(VecDeque::from([(
            "/proc/loadavg",
            "41.2 5.0 3.0",
        )])));
        let opts = GateOpts {
            max_load: 30.0,
            ..GateOpts::default()
        };
        let stop = AtomicBool::new(false);
        let result = run_with_proc(&req, &opts, &stop, &proc, &|_| {
            stop.store(true, Ordering::Relaxed)
        })
        .unwrap();
        assert_eq!(result.fail_kind, Some(FailKind::Wait));
        assert_eq!(result.error.as_deref(), Some("adapter is shutting down"));
        assert_eq!(result.waits[0].reason, "machine load");
        assert!(!req.cwd.join(&req.work).exists());
        let id = engine_id(req.engine.as_deref().unwrap()).unwrap();
        assert!(EngineLock::try_acquire(&req.state, &id).unwrap().is_some());
        assert!(EngineLock::try_slot(&req.state, 1).unwrap().is_some());
    }
    #[test]
    fn a_conflict_retries_with_backoff_and_retains_each_log() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(
            dir.path(),
            "export FAKE_MODE=conflict FAKE_CONFLICT_COUNTER=counter FAKE_CONFLICT_ATTEMPTS=2",
        );
        let opts = GateOpts {
            backoff_ms: [25, 80, 90, 100, 110],
            ..GateOpts::default()
        };
        let notices = RefCell::new(Vec::new());
        let proc = Readings(RefCell::new(VecDeque::new()));
        let result = run_with_proc(&req, &opts, &AtomicBool::new(false), &proc, &|line| {
            notices.borrow_mut().push(line.to_owned());
        })
        .unwrap();
        assert!(result.run.ok, "{result:?}");
        assert_eq!(result.fail_kind, None);
        assert_eq!(result.attempts.len(), 3);
        assert_eq!(result.waits.len(), 2);
        let notices = notices.into_inner();
        for (index, delay) in [(0, 25), (1, 80)] {
            let failed = &result.attempts[index];
            let next = &result.attempts[index + 1];
            assert_ne!(failed.log, next.log);
            assert_eq!(failed.number, index + 1);
            assert!(next.ended_at - failed.ended_at >= f64::from(delay) / 1000.0);
            assert!(fs::read_to_string(&failed.log)
                .unwrap()
                .contains("conflicting instance"));
            assert_eq!(result.waits[index].reason, "conflicting instance");
            assert!(notices[index].contains(&format!("retry in {delay}ms")));
        }
        assert_eq!(result.attempts[2].log, result.run.log);
        assert!(fs::read_to_string(&result.run.log)
            .unwrap()
            .contains("Result: Succeeded"));
    }

    #[test]
    fn a_persistent_conflict_reports_the_retry_cap() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), "export FAKE_MODE=conflict");
        let proc = Readings(RefCell::new(VecDeque::new()));
        let opts = GateOpts {
            retries: 2,
            backoff_ms: [5, 10, 20, 40, 60],
            ..GateOpts::default()
        };
        let result = run_with_proc(&req, &opts, &AtomicBool::new(false), &proc, &|_| {}).unwrap();
        assert_eq!(result.fail_kind, Some(FailKind::Conflict));
        assert!(!result.run.ok);
        assert_eq!(result.attempts.len(), 3);
        assert_eq!(result.waits.len(), 2);
        assert_eq!(
            result.error.as_deref(),
            Some("conflicting instance: another UnrealBuildTool is running for this engine (mutex 01234567)")
        );
    }

    #[test]
    fn a_conflict_with_no_log_notice_still_respects_the_wait_budget() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), "exit 10");
        let proc = Readings(RefCell::new(VecDeque::new()));
        let opts = GateOpts {
            wait: Duration::from_secs(1),
            ..GateOpts::default()
        };
        let result = run_with_proc(&req, &opts, &AtomicBool::new(false), &proc, &|_| {}).unwrap();
        assert_eq!(result.fail_kind, Some(FailKind::Conflict));
        assert!(result.run.parsed.conflicting_instance);
        assert_eq!(result.attempts.len(), 1);
        assert!(result.waits.is_empty());
        let id = engine_id(req.engine.as_deref().unwrap()).unwrap();
        assert!(result
            .error
            .unwrap()
            .ends_with(&format!("(mutex {})", &id[..8])));
    }

    #[test]
    fn a_conflict_line_overrides_a_zero_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(
            dir.path(),
            "echo 'Result: Failed (ConflictingInstance)'\nexit 0",
        );
        let proc = Readings(RefCell::new(VecDeque::new()));
        let opts = GateOpts {
            retries: 0,
            ..GateOpts::default()
        };
        let result = run_with_proc(&req, &opts, &AtomicBool::new(false), &proc, &|_| {}).unwrap();
        assert_eq!(result.run.exit_code, Some(0));
        assert!(!result.run.ok);
        assert_eq!(result.fail_kind, Some(FailKind::Conflict));
        assert_eq!(result.attempts.len(), 1);
    }
}
