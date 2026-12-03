//! Combine bounded per-run results into pass rates and verdicts.

use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};
use std::io;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::parse::{Parsed, TestResult, MAX_TESTS};
use crate::caps::Ended;
use crate::verbs::usage;
use crate::STOPPING;

pub struct Config {
    runs: u16,
    timeout: Duration,
    budget: Duration,
    pub(super) previously_passing: BTreeSet<String>,
    pub(super) known: BTreeMap<String, bool>,
}

impl Config {
    pub fn new(runs: u16, timeout: Duration, budget: Duration) -> io::Result<Self> {
        let bounds = Duration::from_secs(1)..=Duration::from_secs(3300);
        if !(1..=200).contains(&runs) || !bounds.contains(&timeout) || !bounds.contains(&budget) {
            return Err(usage(
                "expected 1 to 200 runs and time limits from 1 to 3300 seconds",
            ));
        }
        Ok(Self {
            runs,
            timeout,
            budget,
            previously_passing: BTreeSet::new(),
            known: BTreeMap::new(),
        })
    }
}

/// Runs one test command. Preserve the deadline across all attempts.
pub trait Runner {
    fn run(&self, timeout: Duration, deadline: Instant) -> io::Result<Run>;
}

pub struct Run {
    pub output: Parsed,
    pub ended: Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    Pass,
    Flaky,
    Consistent,
    NewRegression,
    Excused,
    Ignored,
}

#[derive(Debug, Serialize)]
pub struct TestSummary {
    pub name: String,
    pub verdict: Verdict,
    pub passed: u16,
    pub failed: u16,
    pub ignored: u16,
    pub failed_runs: Vec<u16>,
    pub pass_rate: Option<f64>,
    pub expired: bool,
}

#[derive(Debug, Serialize)]
pub struct RunSummary {
    pub number: u16,
    pub status: &'static str,
    pub tests: usize,
}

#[derive(Debug, Serialize)]
pub struct ScanResult {
    pub runs_requested: u16,
    pub runs_done: u16,
    pub incomplete: bool,
    pub unparsed: u16,
    pub runs: Vec<RunSummary>,
    pub tests: Vec<TestSummary>,
    pub expired_known: Vec<String>,
}

impl ScanResult {
    pub fn passed(&self) -> bool {
        !self.incomplete
            && self.runs.iter().all(|run| run.status == "parsed")
            && self.tests.iter().all(|test| {
                matches!(
                    test.verdict,
                    Verdict::Pass | Verdict::Ignored | Verdict::Excused
                )
            })
    }
}

#[derive(Default)]
struct Count {
    passed: u16,
    failed: u16,
    ignored: u16,
    failed_runs: Vec<u16>,
}

impl Count {
    fn observe(&mut self, status: TestResult, run: u16) {
        match status {
            TestResult::Pass => self.passed += 1,
            TestResult::Fail => {
                self.failed += 1;
                if self.failed_runs.len() < 20 {
                    self.failed_runs.push(run);
                }
            }
            TestResult::Ignored => self.ignored += 1,
        }
    }

    fn summary(self, name: String, config: &Config, runs: u16, incomplete: bool) -> TestSummary {
        let (expired, excused) = match config.known.get(&name) {
            Some(true) => (true, false),
            Some(false) => (false, true),
            None => (false, false),
        };
        let verdict = match (self.failed > 0, self.passed > 0) {
            (false, true) => Verdict::Pass,
            (false, false) => Verdict::Ignored,
            (true, _) if excused => Verdict::Excused,
            (true, true) => Verdict::Flaky,
            (true, false)
                if !incomplete
                    && self.failed == runs
                    && config.previously_passing.contains(&name) =>
            {
                Verdict::NewRegression
            }
            (true, false) => Verdict::Consistent,
        };
        let observed = self.passed + self.failed;
        let pass_rate = (observed > 0).then(|| f64::from(self.passed) / f64::from(observed));
        TestSummary {
            name,
            verdict,
            passed: self.passed,
            failed: self.failed,
            ignored: self.ignored,
            failed_runs: self.failed_runs,
            pass_rate,
            expired,
        }
    }
}

/// Run attempts in order and aggregate their results.
pub fn scan(config: &Config, runner: &dyn Runner) -> io::Result<ScanResult> {
    let deadline = Instant::now() + config.budget;
    let mut tests: BTreeMap<String, Count> = BTreeMap::new();
    let mut runs = Vec::new();
    let mut limited = false;
    let mut unparsed = 0;
    for number in 1..=config.runs {
        if Instant::now() >= deadline || STOPPING.load(Ordering::Relaxed) {
            break;
        }
        let run = runner.run(config.timeout, deadline)?;
        let status = run_status(&run);
        let n = run.output.tests.len();
        unparsed += u16::from(n == 0);
        limited |= run.output.limited;
        for (name, status) in run.output.tests {
            let at_limit = tests.len() >= MAX_TESTS;
            match tests.entry(name) {
                Entry::Occupied(mut entry) => entry.get_mut().observe(status, number),
                Entry::Vacant(_) if at_limit => limited = true,
                Entry::Vacant(entry) => entry.insert(Count::default()).observe(status, number),
            }
        }
        runs.push(RunSummary {
            number,
            status,
            tests: n,
        });
    }
    let runs_done = runs.len() as u16;
    let incomplete = runs_done < config.runs || limited;
    let tests = tests
        .into_iter()
        .map(|(name, count)| count.summary(name, config, runs_done, incomplete))
        .collect();
    let expired_known = config
        .known
        .iter()
        .filter(|(_, expired)| **expired)
        .map(|(name, _)| name.clone())
        .collect();
    Ok(ScanResult {
        runs_requested: config.runs,
        runs_done,
        incomplete,
        unparsed,
        runs,
        tests,
        expired_known,
    })
}

fn run_status(run: &Run) -> &'static str {
    if run.output.limited {
        return "output-limit";
    }
    match run.ended {
        Ended::Exited(_) if run.output.tests.is_empty() => "unparsed",
        Ended::Exited(0) => "parsed",
        Ended::Exited(_)
            if run
                .output
                .tests
                .values()
                .any(|state| *state == TestResult::Fail) =>
        {
            "parsed"
        }
        Ended::Exited(_) => "command-failed",
        Ended::Signaled(_) => "signaled",
        Ended::Aborted => "aborted",
        Ended::Capped(_) => "timed-out",
    }
}
