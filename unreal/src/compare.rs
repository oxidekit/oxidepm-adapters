//! Time alternating packaged games through Unreal's game runner.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use oxidepm_adapter_proto::messages::InvokeResult;
use oxidepm_adapter_runs::caps::Ended;
use oxidepm_adapter_runs::line_judge::{
    judge_row, FailureCode, PassRule, Row, RowInput, RowVerdict,
};
use oxidepm_adapter_runs::record::new_run_id;
use oxidepm_adapter_runs::timing::{
    self, MonotonicClock, RunOutcome, RunRequest, Runner, SandboxLoad,
};
use oxidepm_adapter_sdk::Output;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::flags::Kind;
use crate::run::{self, Refused, Request};
use crate::spec;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Comparison {
    name: String,
    baseline_exe: PathBuf,
    candidate_exe: PathBuf,
    #[serde(default = "default_rounds")]
    rounds: u32,
    timeout_secs: u64,
    max_load: Option<f64>,
    noise_pct: Option<f64>,
    ok_marker: Option<String>,
    #[serde(default)]
    args: Vec<String>,
}

fn default_rounds() -> u32 {
    3
}

#[derive(Serialize)]
struct Pair<'a> {
    name: &'a str,
    rounds: u32,
    timeout_secs: u64,
    max_load: Option<f64>,
    noise_pct: Option<f64>,
    require_host_metrics: bool,
    baseline: Arm<'a>,
    candidate: Arm<'a>,
}

#[derive(Serialize)]
struct Arm<'a> {
    argv: Vec<&'a str>,
    ok_line: Option<&'a str>,
}

impl<'a> Arm<'a> {
    fn new(exe: &'a Path, args: &'a [String], ok_line: Option<&'a str>) -> Result<Self, Refused> {
        let program = exe
            .to_str()
            .ok_or_else(|| Refused("comparison executables need UTF-8 paths".into()))?;
        Ok(Self {
            argv: std::iter::once(program)
                .chain(args.iter().map(String::as_str))
                .collect(),
            ok_line,
        })
    }
}

impl Comparison {
    fn load(cwd: &Path, path: &str) -> Result<(Self, timing::Spec), Refused> {
        let (mut comparison, _) = spec::read::<Self>(cwd, path)?;
        comparison.baseline_exe =
            run::canonical_inside(cwd, &comparison.baseline_exe, "baseline executable")?;
        comparison.candidate_exe =
            run::canonical_inside(cwd, &comparison.candidate_exe, "candidate executable")?;
        spec::check_extra(&comparison.args)?;
        let marker = comparison.ok_marker.as_deref().map(regex::escape);
        if marker.as_ref().is_some_and(|m| {
            m.is_empty() || m.contains(['\r', '\n', '\0']) || m.chars().count() > 256
        }) {
            return Err(Refused("ok_marker must be nonempty single-line text that fits a 256-character escaped pattern".into()));
        }
        let common = toml::to_string(&Pair {
            name: &comparison.name,
            rounds: comparison.rounds,
            timeout_secs: comparison.timeout_secs,
            max_load: comparison.max_load,
            noise_pct: comparison.noise_pct,
            require_host_metrics: comparison.max_load.is_some(),
            baseline: Arm::new(
                &comparison.baseline_exe,
                &comparison.args,
                marker.as_deref(),
            )?,
            candidate: Arm::new(
                &comparison.candidate_exe,
                &comparison.args,
                marker.as_deref(),
            )?,
        })
        .map_err(|e| Refused(format!("comparison spec: {e}")))?;
        let pair = timing::Spec::parse(common.as_bytes(), cwd)
            .map_err(|e| Refused(format!("comparison spec: {e}")))?;
        Ok((comparison, pair))
    }
}

pub fn invoke(
    cwd: &Path,
    state: &Path,
    path: &str,
    dry_run: bool,
    deadline: Instant,
    out: &Output,
    stop: &AtomicBool,
) -> Result<InvokeResult, Refused> {
    let (comparison, spec) = Comparison::load(cwd, path)?;
    let mut runner = GameRunner {
        cwd,
        state,
        work: Path::new(".oxidepm/unreal/comparisons").join(new_run_id()),
        deadline,
        stop,
    };
    // Validate both Unreal requests before starting either arm.
    for exe in [&comparison.baseline_exe, &comparison.candidate_exe] {
        let req = runner.request(exe, comparison.args.clone(), "preview");
        run::run(&req, stop)?;
    }
    if dry_run {
        out.stdout(format!(
            "dry run: would alternate baseline and candidate for {} rounds\n",
            comparison.rounds
        ));
        return Ok(InvokeResult {
            exit_code: 0,
            result: Some(json!({
                "dry_run": true,
                "name": comparison.name,
                "rounds": comparison.rounds,
                "timeout_secs": comparison.timeout_secs,
                "max_load": comparison.max_load,
                "require_host_metrics": comparison.max_load.is_some(),
                "baseline_exe": comparison.baseline_exe,
                "candidate_exe": comparison.candidate_exe,
            })),
        });
    }
    let result = timing::pair(
        &spec,
        &mut MonotonicClock::default(),
        &mut SandboxLoad,
        &mut runner,
    );
    out.stdout(format!("comparison {} {}\n", result.name, result.verdict));
    for line in result.reason.iter().chain(&result.notes) {
        out.stdout(format!("{line}\n"));
    }
    Ok(InvokeResult {
        exit_code: result.verdict.exit_code(),
        result: Some(
            serde_json::to_value(result).map_err(|e| Refused(format!("comparison result: {e}")))?,
        ),
    })
}

struct GameRunner<'a> {
    cwd: &'a Path,
    state: &'a Path,
    work: PathBuf,
    deadline: Instant,
    stop: &'a AtomicBool,
}

impl GameRunner<'_> {
    fn request(&self, exe: &Path, args: Vec<String>, label: &str) -> Request {
        let mut req = Request::project_run(Kind::Game, self.cwd, self.state, self.work.join(label));
        req.exe = Some(exe.into());
        req.extra = args;
        req
    }
}

impl Runner for GameRunner<'_> {
    fn run(&mut self, request: RunRequest<'_>) -> io::Result<RunOutcome> {
        let now = Instant::now();
        let deadline = self
            .deadline
            .min(now + request.timeout.min(request.pair_time_left));
        let argv = request.command.argv();
        let args = argv[1..]
            .iter()
            .map(|arg| arg.to_str().expect("arguments came from TOML").to_owned())
            .collect();
        let mut req = self.request(
            Path::new(&argv[0]),
            args,
            &format!("{}-{}", request.arm, request.round),
        );
        req.dry_run = false;
        req.timeout = deadline.saturating_duration_since(now);
        req.project_run.as_mut().expect("project request").deadline = Some(deadline);
        let run = run::run(&req, self.stop).map_err(|Refused(e)| io::Error::other(e))?;
        let exit = run.ended();
        let log = PathBuf::from(run.log);
        let failure = match exit {
            Some(Ended::Exited(0)) if !run.log_complete => {
                Some("the captured log is incomplete".into())
            }
            Some(exit) => failed(request.command.ok_line(), exit, &log),
            None => Some("the exit status is unavailable".into()),
        };
        Ok(RunOutcome {
            elapsed: run.elapsed,
            failure,
            log: run.log_sha256.is_some().then_some(log),
        })
    }

    fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }
}

fn failed(rule: Option<&PassRule>, exit: Ended, log: &Path) -> Option<String> {
    if rule.is_none() && exit == Ended::Exited(0) {
        return None;
    }
    let row = Row {
        pass: rule.cloned(),
        ..Row::new("comparison")
    };
    let input = RowInput {
        exit,
        log_path: log.into(),
    };
    match judge_row(&row, &input) {
        RowVerdict::Pass => None,
        RowVerdict::Fail {
            code: FailureCode::PassLineMissing,
            text,
        } => Some(format!("ok_marker: {text}")),
        RowVerdict::Fail { text, .. } => Some(text),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use super::*;
    use oxidepm_adapter_runs::timing::{
        Arm, Clock, HostMetrics, LoadSource, PairResult, Sample, Verdict,
    };

    #[derive(Default)]
    struct ScriptClock(Duration);

    impl Clock for ScriptClock {
        fn now(&mut self) -> Duration {
            self.0
        }

        fn sleep(&mut self, duration: Duration) {
            self.0 += duration;
        }
    }

    struct FixedLoad(Sample);

    impl LoadSource for FixedLoad {
        fn sample(&mut self) -> Sample {
            self.0
        }
    }

    struct Replay<'a> {
        cwd: &'a Path,
        candidate_ms: u64,
        good_candidate: bool,
    }

    impl Runner for Replay<'_> {
        fn run(&mut self, request: RunRequest<'_>) -> io::Result<RunOutcome> {
            assert_eq!(request.timeout, Duration::from_secs(5));
            let (program, millis, log_file) = match request.arm {
                Arm::Baseline => ("Baseline.sh", 100, "pass.log"),
                Arm::Candidate => (
                    "Candidate.sh",
                    self.candidate_ms,
                    if self.good_candidate {
                        "pass.log"
                    } else {
                        "fail.log"
                    },
                ),
            };
            assert_eq!(
                Path::new(&request.command.argv()[0]),
                self.cwd.join(program)
            );
            let path = self.cwd.join(log_file);
            Ok(RunOutcome {
                elapsed: Duration::from_millis(millis),
                failure: failed(request.command.ok_line(), Ended::Exited(0), &path),
                log: Some(path),
            })
        }
    }

    fn replay(candidate_ms: u64, load: Option<f64>, good_candidate: bool) -> PairResult {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-packaged-game");
        for name in ["Baseline.sh", "Candidate.sh"] {
            fs::copy(&fixture, cwd.join(name)).unwrap();
        }
        fs::write(cwd.join("pass.log"), "READY [A.B]\n").unwrap();
        fs::write(cwd.join("fail.log"), "READY A\n").unwrap();
        fs::write(
            cwd.join("compare.toml"),
            r#"
name = "timing-fixture"
baseline_exe = "Baseline.sh"
candidate_exe = "Candidate.sh"
timeout_secs = 5
max_load = 2
noise_pct = 5
ok_marker = "READY [A.B]"
"#,
        )
        .unwrap();
        let (_, spec) = Comparison::load(&cwd, "compare.toml").unwrap();
        let sample = Sample {
            load,
            mem_avail_kib: load.map(|_| 1000),
            swap_free_kib: load.map(|_| 0),
            cpu_psi: None,
        };
        timing::pair(
            &spec,
            &mut ScriptClock::default(),
            &mut FixedLoad(sample),
            &mut Replay {
                cwd: &cwd,
                candidate_ms,
                good_candidate,
            },
        )
    }

    #[test]
    fn scripted_packages_classify_identical_and_non_overlapping_times() {
        for (candidate_ms, verdict, code) in [
            (100, Verdict::Noise, 0),
            (130, Verdict::RealSlower, 1),
            (70, Verdict::RealFaster, 0),
        ] {
            let result = replay(candidate_ms, Some(1.0), true);
            assert_eq!(result.verdict, verdict);
            assert_eq!(result.verdict.exit_code(), code);
            assert_eq!(result.host_metrics, HostMetrics::Available);
            assert_eq!(
                result
                    .runs
                    .iter()
                    .map(|run| (run.round, run.arm))
                    .collect::<Vec<_>>(),
                [
                    (1, Arm::Baseline),
                    (1, Arm::Candidate),
                    (2, Arm::Baseline),
                    (2, Arm::Candidate),
                    (3, Arm::Baseline),
                    (3, Arm::Candidate),
                ],
            );
        }
    }

    #[test]
    fn scripted_packages_report_inconclusive_when_evidence_fails() {
        for (load, good_candidate, reason) in [
            (Some(6.0), true, "exceeds max_load"),
            (None, true, "missing required host metrics"),
            (Some(1.0), false, "candidate round 1: ok_marker"),
        ] {
            let result = replay(130, load, good_candidate);
            assert_eq!(result.verdict, Verdict::Inconclusive);
            assert_eq!(result.verdict.exit_code(), 3);
            assert!(result.reason.unwrap().contains(reason));
        }
    }
}
