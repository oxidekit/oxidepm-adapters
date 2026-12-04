//! Verdicts for completed or interrupted timing pairs.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::measure::measure;
use super::stats::{relative_difference, summarize, Stats};
use super::{Arm, Clock, LoadSource, Run, Runner, Spec};

/// Whether a comparison distinguishes a timing change from ordinary variation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    Noise,
    RealSlower,
    RealFaster,
    Inconclusive,
}

impl Verdict {
    /// The exit status for a timing gate.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Noise | Self::RealFaster => 0,
            Self::RealSlower => 1,
            Self::Inconclusive => 3,
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Noise => "noise",
            Self::RealSlower => "real-slower",
            Self::RealFaster => "real-faster",
            Self::Inconclusive => "inconclusive",
        })
    }
}

/// Whether all, some or none of the required host measurements were supplied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostMetrics {
    Available,
    Partial,
    Unavailable,
}

/// A timing verdict and the measurements used to reach it.
#[derive(Debug, Serialize, Deserialize)]
pub struct PairResult {
    pub name: String,
    pub rounds: u32,
    pub runs: Vec<Run>,
    pub baseline: Option<Stats>,
    pub candidate: Option<Stats>,
    pub relative_difference: Option<f64>,
    pub threshold: Option<f64>,
    pub max_load: f64,
    pub host_metrics: HostMetrics,
    pub host_metrics_reason: Option<String>,
    pub verdict: Verdict,
    pub reason: Option<String>,
    pub notes: Vec<String>,
}

/// Compare baseline and candidate in alternating order using the supplied observations.
/// This function returns the result without writing adapter state.
pub fn pair(
    spec: &Spec,
    clock: &mut dyn Clock,
    load: &mut dyn LoadSource,
    runner: &mut dyn Runner,
) -> PairResult {
    let runs = measure(spec, clock, load, runner);
    let missing = missing_metrics(&runs);
    let available = runs.iter().any(|run| {
        run.load_start.is_some()
            || run.load_end.is_some()
            || run.mem_avail_kib.is_some()
            || run.mem_avail_end_kib.is_some()
            || run.swap_free_kib.is_some()
            || run.swap_free_end_kib.is_some()
            || run.cpu_psi.is_some()
            || run.cpu_psi_end.is_some()
    });
    let (host_metrics, host_metrics_reason) = if !available {
        (
            HostMetrics::Unavailable,
            Some(load.unavailable_reason().into()),
        )
    } else if missing.is_empty() {
        (HostMetrics::Available, None)
    } else {
        (
            HostMetrics::Partial,
            Some(format!("missing host metrics: {}", missing.join(", "))),
        )
    };
    let highest = runs
        .iter()
        .flat_map(|run| [(run, "start", run.load_start), (run, "end", run.load_end)])
        .filter_map(|(run, when, value)| Some((run, when, value?)))
        .max_by(|a, b| a.2.total_cmp(&b.2));
    let mut notes = Vec::new();
    if highest.is_none() {
        notes.push("host load not measured".into());
    } else if missing.contains(&"load_start") || missing.contains(&"load_end") {
        notes.push("host load only partially measured".into());
    }
    let baseline = arm_stats(&runs, Arm::Baseline);
    let candidate = arm_stats(&runs, Arm::Candidate);
    let stats = baseline.zip(candidate);
    let relative_difference = stats.map(|(b, c)| relative_difference(&b, &c));
    let threshold = stats.map(|(b, c)| (spec.noise_pct / 100.0).max(b.spread).max(c.spread));

    let reason = if let Some(run) = runs.iter().find(|run| run.bad) {
        Some(format!(
            "{} round {}: {}",
            run.arm,
            run.round,
            run.failure.as_deref().unwrap_or("bad run")
        ))
    } else if runs.len() != spec.rounds as usize * 2 {
        let stopped = if runner.is_stopping() {
            "the runner stopped"
        } else {
            "the pair reached its time limit"
        };
        Some(format!(
            "{stopped} after {} of {} runs",
            runs.len(),
            spec.rounds * 2
        ))
    } else if spec.require_host_metrics && !missing.is_empty() {
        Some(format!(
            "missing required host metrics: {}",
            missing.join(", ")
        ))
    } else if let Some((run, when, value)) = highest.filter(|&(_, _, value)| value > spec.max_load)
    {
        Some(format!(
            "{} round {} {when} load {value} exceeds max_load {}",
            run.arm, run.round, spec.max_load
        ))
    } else if stats.is_none() {
        Some("could not calculate timing statistics from the durations".into())
    } else {
        None
    };

    let verdict = if reason.is_some() {
        Verdict::Inconclusive
    } else {
        let (baseline, candidate) = stats.expect("statistics were checked");
        let d = relative_difference.expect("difference was calculated");
        let threshold = threshold.expect("threshold was calculated");
        if d.abs() <= threshold {
            Verdict::Noise
        } else if d > threshold && candidate.min > baseline.max {
            Verdict::RealSlower
        } else if d < -threshold && candidate.max < baseline.min {
            Verdict::RealFaster
        } else {
            notes.push("ranges overlap".into());
            Verdict::Noise
        }
    };
    PairResult {
        name: spec.name.clone(),
        rounds: spec.rounds,
        runs,
        baseline,
        candidate,
        relative_difference,
        threshold,
        max_load: spec.max_load,
        host_metrics,
        host_metrics_reason,
        verdict,
        reason,
        notes,
    }
}

fn arm_stats(runs: &[Run], arm: Arm) -> Option<Stats> {
    let durations: Vec<_> = runs
        .iter()
        .filter(|run| run.arm == arm && !run.bad)
        .map(|run| run.wall_ms)
        .collect();
    summarize(&durations)
}

fn missing_metrics(runs: &[Run]) -> Vec<&'static str> {
    // PSI depends on kernel support and is optional.
    let mut missing = Vec::new();
    if runs.is_empty() || runs.iter().any(|run| run.load_start.is_none()) {
        missing.push("load_start");
    }
    if runs.is_empty() || runs.iter().any(|run| run.load_end.is_none()) {
        missing.push("load_end");
    }
    if runs.is_empty()
        || runs
            .iter()
            .any(|run| run.mem_avail_kib.is_none() || run.mem_avail_end_kib.is_none())
    {
        missing.push("mem_avail_kib");
    }
    if runs.is_empty()
        || runs
            .iter()
            .any(|run| run.swap_free_kib.is_none() || run.swap_free_end_kib.is_none())
    {
        missing.push("swap_free_kib");
    }
    missing
}
