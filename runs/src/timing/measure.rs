//! Interleaved execution and the observations for each run.

use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::load::{nonnegative, LoadSource, Sample};
use super::{Arm, CommandSpec, Spec};

const PAIR_LIMIT: Duration = Duration::from_secs(3500);

/// Monotonic time and the pause between runs.
pub trait Clock {
    fn now(&mut self) -> Duration;
    fn sleep(&mut self, time: Duration);
}

/// Clock backed by the system monotonic clock.
pub struct MonotonicClock(Instant);

impl Default for MonotonicClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl Clock for MonotonicClock {
    fn now(&mut self) -> Duration {
        self.0.elapsed()
    }

    fn sleep(&mut self, time: Duration) {
        std::thread::sleep(time);
    }
}

/// A single timed run of an arm.
pub struct RunRequest<'a> {
    pub arm: Arm,
    pub round: u32,
    pub command: &'a CommandSpec,
    pub timeout: Duration,
    pub pair_time_left: Duration,
}

/// A runner reports monotonic elapsed time, any failed check and the optional log path.
pub struct RunOutcome {
    pub elapsed: Duration,
    pub failure: Option<String>,
    pub log: Option<PathBuf>,
}

/// Executes one command using the supplied timeout and remaining pair budget.
///
/// Implementations should check the command's exit status and its success marker,
/// if set. A start or supervision error makes the run bad.
pub trait Runner {
    fn run(&mut self, request: RunRequest<'_>) -> io::Result<RunOutcome>;

    /// Whether the runner should stop accepting work.
    fn is_stopping(&self) -> bool {
        false
    }
}

/// Evidence for one baseline or candidate run.
#[derive(Debug, Serialize, Deserialize)]
pub struct Run {
    pub arm: Arm,
    pub round: u32,
    pub wall_ms: f64,
    pub load_start: Option<f64>,
    pub load_end: Option<f64>,
    pub mem_avail_kib: Option<u64>,
    pub swap_free_kib: Option<u64>,
    pub cpu_psi: Option<f64>,
    pub mem_avail_end_kib: Option<u64>,
    pub swap_free_end_kib: Option<u64>,
    pub cpu_psi_end: Option<f64>,
    pub bad: bool,
    pub failure: Option<String>,
    pub log: Option<PathBuf>,
}

pub(super) fn measure(
    spec: &Spec,
    clock: &mut dyn Clock,
    load: &mut dyn LoadSource,
    runner: &mut dyn Runner,
) -> Vec<Run> {
    let start = clock.now();
    let settle = Duration::from_secs(spec.settle_secs);
    let timeout = Duration::from_secs(spec.timeout_secs);
    let mut runs = Vec::with_capacity(spec.rounds as usize * 2);
    for round in 1..=spec.rounds {
        for (arm, command) in [
            (Arm::Baseline, &spec.baseline),
            (Arm::Candidate, &spec.candidate),
        ] {
            let remaining = PAIR_LIMIT.saturating_sub(clock.now().saturating_sub(start));
            if remaining.is_zero() || runner.is_stopping() {
                return runs;
            }
            if !runs.is_empty() && !settle.is_zero() {
                if remaining <= settle {
                    return runs;
                }
                clock.sleep(settle);
            }
            let before = load.sample();
            let run_start = clock.now();
            let pair_time_left = PAIR_LIMIT.saturating_sub(run_start.saturating_sub(start));
            if pair_time_left.is_zero() || runner.is_stopping() {
                return runs;
            }
            let outcome = runner.run(RunRequest {
                arm,
                round,
                command,
                timeout,
                pair_time_left,
            });
            let after = load.sample();
            let outcome = outcome.unwrap_or_else(|error| RunOutcome {
                elapsed: clock.now().saturating_sub(run_start),
                failure: Some(format!("could not execute the command: {error}")),
                log: None,
            });
            runs.push(observation(arm, round, before, after, outcome));
        }
    }
    runs
}

fn observation(arm: Arm, round: u32, before: Sample, after: Sample, outcome: RunOutcome) -> Run {
    Run {
        arm,
        round,
        wall_ms: outcome.elapsed.as_secs_f64() * 1000.0,
        load_start: before.load.and_then(nonnegative),
        load_end: after.load.and_then(nonnegative),
        mem_avail_kib: before.mem_avail_kib,
        swap_free_kib: before.swap_free_kib,
        cpu_psi: before.cpu_psi.and_then(nonnegative),
        mem_avail_end_kib: after.mem_avail_kib,
        swap_free_end_kib: after.swap_free_kib,
        cpu_psi_end: after.cpu_psi.and_then(nonnegative),
        bad: outcome.failure.is_some(),
        failure: outcome.failure,
        log: outcome.log,
    }
}
