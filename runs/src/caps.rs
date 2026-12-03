//! Caps on a run: wall time and a declared money cap. A program runs in a process group of its
//! own and is ended by that group, never by name.
//!
//! The adapter starts the group itself (a new session whose leader is the program). It can only
//! end what stays in that group; a program that moves a child into another session is outside
//! this method.

use std::fs::File;
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub const MAX_WALL_SECS: u64 = 3500;
pub const DEFAULT_WALL_SECS: u64 = 300;
const GRACE: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(20);

/// Money the caller declares for a run. The adapter never spends: it counts one unit of cost for
/// each `unit_secs` the run is alive (the first unit is counted when the run starts) and stops
/// the run before the count would pass `cap`. All numbers are whole units the caller chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoneyCap {
    pub cap: u64,
    pub unit_cost: u64,
    pub unit_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caps {
    pub wall_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub money: Option<MoneyCap>,
}

impl Caps {
    pub fn new(wall_secs: Option<u64>, money: Option<MoneyCap>) -> Result<Caps, String> {
        let wall_secs = wall_secs.unwrap_or(DEFAULT_WALL_SECS);
        if wall_secs == 0 || wall_secs > MAX_WALL_SECS {
            return Err(format!("--wall must be 1 to {MAX_WALL_SECS} seconds"));
        }
        if let Some(m) = money {
            if m.unit_cost == 0 || m.unit_secs == 0 {
                return Err("the money cap needs a unit cost and unit seconds above zero".into());
            }
        }
        Ok(Caps { wall_secs, money })
    }
}

/// Counts money against a cap.
#[derive(Debug)]
pub struct MoneyMeter {
    cap: MoneyCap,
    units: u64,
}

impl MoneyMeter {
    pub fn new(cap: MoneyCap) -> MoneyMeter {
        MoneyMeter { cap, units: 0 }
    }

    pub fn spent(&self) -> u64 {
        self.units.saturating_mul(self.cap.unit_cost)
    }

    /// Count `units` more. Refuses, counting nothing, when that would pass the cap.
    pub fn charge(&mut self, units: u64) -> Result<u64, u64> {
        let within = self
            .units
            .checked_add(units)
            .and_then(|total| Some((total, total.checked_mul(self.cap.unit_cost)?)))
            .filter(|(_, cost)| *cost <= self.cap.cap);
        let Some((total, _)) = within else {
            return Err(self.spent());
        };
        self.units = total;
        Ok(self.spent())
    }

    /// The units that should have been counted when `elapsed` has passed.
    pub fn due(&self, elapsed: Duration) -> u64 {
        elapsed.as_secs() / self.cap.unit_secs + 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapKind {
    Wall,
    Money,
}

impl CapKind {
    pub fn name(self) -> &'static str {
        match self {
            CapKind::Wall => "wall",
            CapKind::Money => "money",
        }
    }
}

/// How a supervised run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Exited(i32),
    Signaled(i32),
    Capped(CapKind),
    /// The adapter was stopping.
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Supervised {
    pub ended: Ended,
    pub elapsed: Duration,
    pub spent: Option<u64>,
    pub group_signals: Vec<&'static str>,
}

/// Start `command` as the leader of a new session and process group, input closed, output into
/// `log`.
pub fn spawn_group(command: &mut Command, log: &File) -> io::Result<Child> {
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?);
    // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

fn signal_group(pgid: i32, signal: i32) -> bool {
    // SAFETY: a negative pid addresses the group; the leader is not reaped yet, so the group id
    // cannot belong to anyone else.
    unsafe { libc::kill(-pgid, signal) == 0 }
}

/// Is the leader gone (a zombie counts), without reaping it?
fn leader_done(pid: u32) -> bool {
    // SAFETY: waitid with WNOWAIT only peeks; `info` is a plain out parameter.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let rc = libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        rc == 0 && info.si_pid() != 0
    }
}

fn end_group(child: &Child) -> Vec<&'static str> {
    let pgid = child.id() as i32;
    let mut signals = Vec::with_capacity(2);
    if signal_group(pgid, libc::SIGTERM) {
        signals.push("SIGTERM");
    }
    let until = Instant::now() + GRACE;
    while Instant::now() < until && !leader_done(child.id()) {
        std::thread::sleep(POLL);
    }
    if signal_group(pgid, libc::SIGKILL) {
        signals.push("SIGKILL");
    }
    signals
}

/// Wait for the program, ending its group when a cap is reached or `stop` is set, and sweep
/// the group when the program is over.
pub fn supervise(child: &mut Child, caps: &Caps, stop: &AtomicBool) -> io::Result<Supervised> {
    supervise_group(
        child,
        caps,
        Instant::now(),
        || Ok(stop.load(Ordering::Relaxed)),
        false,
    )
}

pub(crate) fn supervise_row(
    child: &mut Child,
    caps: &Caps,
    start: Instant,
    stop: impl FnMut() -> io::Result<bool>,
) -> io::Result<Supervised> {
    supervise_group(child, caps, start, stop, true)
}

fn supervise_group(
    child: &mut Child,
    caps: &Caps,
    start: Instant,
    mut stop: impl FnMut() -> io::Result<bool>,
    terminate_on_exit: bool,
) -> io::Result<Supervised> {
    let pgid = child.id() as i32;
    let wall = Duration::from_secs(caps.wall_secs);
    let mut meter = caps.money.map(MoneyMeter::new);
    let mut capped =
        if terminate_on_exit && meter.as_mut().is_some_and(|meter| meter.charge(1).is_err()) {
            Some(CapKind::Money)
        } else {
            None
        };
    let mut aborted = false;
    let mut stop_error = None;
    while capped.is_none() {
        if leader_done(child.id()) {
            break;
        }
        let elapsed = start.elapsed();
        aborted = match stop() {
            Ok(stop) => stop,
            Err(error) => {
                stop_error = Some(error);
                true
            }
        };
        if aborted {
            break;
        } else if elapsed >= wall {
            capped = Some(CapKind::Wall);
        } else if let Some(meter) = meter.as_mut() {
            let due = meter.due(elapsed);
            let counted = meter.units;
            if due > counted && meter.charge(due - counted).is_err() {
                capped = Some(CapKind::Money);
            }
        }
        if capped.is_some() {
            break;
        }
        std::thread::sleep(POLL);
    }
    // The leader is still unwaited, so the group ID stays reserved through cleanup.
    let group_signals = if aborted || capped.is_some() || terminate_on_exit {
        end_group(child)
    } else {
        signal_group(pgid, libc::SIGKILL)
            .then_some("SIGKILL")
            .into_iter()
            .collect()
    };
    let elapsed = start.elapsed();
    let status = child.wait()?;
    if let Some(error) = stop_error {
        return Err(error);
    }
    let ended = if aborted {
        Ended::Aborted
    } else if let Some(kind) = capped {
        Ended::Capped(kind)
    } else if let Some(signal) = status.signal() {
        Ended::Signaled(signal)
    } else {
        Ended::Exited(status.code().unwrap_or(-1))
    };
    Ok(Supervised {
        ended,
        elapsed,
        spent: meter.as_ref().map(MoneyMeter::spent),
        group_signals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(cap: u64, unit_cost: u64, unit_secs: u64) -> MoneyCap {
        MoneyCap {
            cap,
            unit_cost,
            unit_secs,
        }
    }

    #[test]
    fn the_meter_counts_and_stops_before_passing_the_cap() {
        let mut meter = MoneyMeter::new(cap(10, 4, 60));
        assert_eq!(meter.charge(1), Ok(4));
        assert_eq!(meter.charge(1), Ok(8));
        assert_eq!(meter.charge(1), Err(8));
        assert_eq!(meter.spent(), 8);
    }

    #[test]
    fn the_meter_does_not_overflow() {
        let mut meter = MoneyMeter::new(cap(u64::MAX, u64::MAX, 1));
        assert_eq!(meter.charge(1), Ok(u64::MAX));
        assert!(meter.charge(1).is_err());
        assert!(meter.charge(u64::MAX).is_err());
        assert_eq!(meter.spent(), u64::MAX);
    }

    #[test]
    fn a_unit_is_due_when_it_starts() {
        let meter = MoneyMeter::new(cap(10, 1, 30));
        assert_eq!(meter.due(Duration::ZERO), 1);
        assert_eq!(meter.due(Duration::from_secs(29)), 1);
        assert_eq!(meter.due(Duration::from_secs(30)), 2);
    }

    #[test]
    fn caps_default_and_refuse_bad_numbers() {
        assert_eq!(Caps::new(None, None).unwrap().wall_secs, DEFAULT_WALL_SECS);
        assert!(Caps::new(Some(0), None).is_err());
        assert!(Caps::new(Some(MAX_WALL_SECS + 1), None).is_err());
        assert!(Caps::new(Some(5), Some(cap(1, 0, 1))).is_err());
        assert!(Caps::new(Some(5), Some(cap(1, 1, 0))).is_err());
    }

    fn run(script: &str, caps: Caps) -> Supervised {
        let dir = tempfile::tempdir().unwrap();
        let log = File::create(dir.path().join("log")).unwrap();
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        let mut child = spawn_group(&mut command, &log).unwrap();
        supervise(&mut child, &caps, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn a_program_that_ends_reports_its_exit_code() {
        let caps = Caps::new(Some(10), None).unwrap();
        assert_eq!(run("exit 3", caps).ended, Ended::Exited(3));
        assert_eq!(run("exit 0", caps).ended, Ended::Exited(0));
    }

    #[test]
    fn the_wall_cap_ends_the_whole_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pid");
        // The shell starts a child that keeps its own pid in a file, then waits.
        let script = format!("sleep 30 & echo $! > {}; wait", marker.display());
        let log = File::create(dir.path().join("log")).unwrap();
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        let mut child = spawn_group(&mut command, &log).unwrap();
        let caps = Caps::new(Some(1), None).unwrap();
        let out = supervise(&mut child, &caps, &AtomicBool::new(false)).unwrap();
        assert_eq!(out.ended, Ended::Capped(CapKind::Wall));
        assert!(out.elapsed < Duration::from_secs(8));
        let pid: i32 = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..100).any(|_| {
            std::thread::sleep(POLL);
            // SAFETY: signal 0 only probes.
            unsafe { libc::kill(pid, 0) != 0 }
        });
        assert!(gone, "the child of the program was left running");
    }

    #[test]
    fn survivors_of_a_finished_program_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pid");
        let script = format!("sleep 30 & echo $! > {}", marker.display());
        let log = File::create(dir.path().join("log")).unwrap();
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        let mut child = spawn_group(&mut command, &log).unwrap();
        let caps = Caps::new(Some(10), None).unwrap();
        let out = supervise(&mut child, &caps, &AtomicBool::new(false)).unwrap();
        assert_eq!(out.ended, Ended::Exited(0));
        let pid: i32 = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..100).any(|_| {
            std::thread::sleep(POLL);
            // SAFETY: signal 0 only probes.
            unsafe { libc::kill(pid, 0) != 0 }
        });
        assert!(gone, "a survivor of the program was left running");
    }

    #[test]
    fn the_money_cap_ends_a_run_after_the_units_it_allows() {
        let caps = Caps::new(Some(30), Some(cap(2, 1, 1))).unwrap();
        let out = run("sleep 20", caps);
        assert_eq!(out.ended, Ended::Capped(CapKind::Money));
        assert_eq!(out.spent, Some(2));
        assert!(out.elapsed >= Duration::from_secs(2));
        assert!(out.elapsed < Duration::from_secs(8));
    }

    #[test]
    fn a_stop_request_ends_the_group_as_aborted() {
        let dir = tempfile::tempdir().unwrap();
        let log = File::create(dir.path().join("log")).unwrap();
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("sleep 20");
        let mut child = spawn_group(&mut command, &log).unwrap();
        let caps = Caps::new(Some(30), None).unwrap();
        let out = supervise(&mut child, &caps, &AtomicBool::new(true)).unwrap();
        assert_eq!(out.ended, Ended::Aborted);
    }
}
