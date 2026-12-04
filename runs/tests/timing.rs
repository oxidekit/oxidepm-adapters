use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::verbs::{execute, Reply};

const SPEC: &str = r#"
name = "build"
rounds = 2
timeout_secs = 4

[baseline]
argv = ["sh", "-c", "echo OK; touch started"]
ok_line = "^OK$"

[candidate]
argv = ["sh", "-c", "echo OK"]
ok_line = "^OK$"
"#;

struct Project {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    state: PathBuf,
}

impl Project {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        let state = root.path().join("state");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir(&state).unwrap();
        fs::write(cwd.join("pair.toml"), SPEC).unwrap();
        Self {
            _root: root,
            cwd,
            state,
        }
    }

    fn call(&self, argv: &[&str], dry_run: bool) -> io::Result<Reply> {
        execute(
            &self.state,
            &InvokeParams {
                verb: "runs-timing".into(),
                cwd: self.cwd.to_str().unwrap().into(),
                argv: argv.iter().map(|arg| (*arg).into()).collect(),
                dry_run,
                actor: ActorView {
                    class: "cli".into(),
                    label: "fixture".into(),
                },
                tty: false,
            },
        )
    }
}

#[test]
fn dry_run_validates_the_pair_and_starts_nothing() {
    let project = Project::new();
    let reply = project
        .call(&["pair", "pair.toml", "--rounds", "1"], true)
        .unwrap();
    assert_eq!(reply.exit_code, 0);
    assert_eq!(reply.data["dry_run"], true);
    assert_eq!(reply.data["rounds"], 1);
    assert!(!project.cwd.join("started").exists());
    assert_eq!(fs::read_dir(&project.state).unwrap().count(), 0);
}

#[test]
fn refuses_unknown_keys_and_out_of_range_options() {
    let project = Project::new();
    for (spec, expected) in [
        (format!("unexpected = true\n{SPEC}"), "unknown field"),
        (SPEC.replace("rounds = 2", "rounds = 21"), "rounds"),
        (
            SPEC.replace("timeout_secs = 4", "timeout_secs = 1501"),
            "timeout_secs",
        ),
        (
            SPEC.replace("rounds = 2", "rounds = 2\nmax_load = nan"),
            "max_load",
        ),
        (
            SPEC.replace("rounds = 2", "rounds = 2\nsettle_secs = 61"),
            "settle_secs",
        ),
        (
            SPEC.replace("argv = [\"sh\", \"-c\", \"echo OK\"]", "argv = []"),
            "argv",
        ),
        (SPEC.replace("^OK$", "["), "ok_line"),
    ] {
        fs::write(project.cwd.join("pair.toml"), spec).unwrap();
        let error = project.call(&["pair", "pair.toml"], true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains(expected), "{error}");
    }
    fs::write(project.cwd.join("pair.toml"), SPEC).unwrap();
    let error = project
        .call(&["pair", "pair.toml", "--rounds", "21"], true)
        .unwrap_err();
    assert!(error.to_string().contains("rounds"), "{error}");
}

#[test]
fn refuses_specs_and_arm_directories_outside_the_project() {
    let project = Project::new();
    let outside = project.state.join("outside.toml");
    fs::write(&outside, SPEC).unwrap();
    symlink(&outside, project.cwd.join("escape.toml")).unwrap();
    symlink(&project.state, project.cwd.join("escape")).unwrap();
    let error = project.call(&["pair", "escape.toml"], true).unwrap_err();
    assert!(error.to_string().contains("outside"), "{error}");

    let spec = SPEC.replace("[candidate]", "[candidate]\ndir = \"escape\"");
    fs::write(project.cwd.join("pair.toml"), spec).unwrap();
    let error = project.call(&["pair", "pair.toml"], true).unwrap_err();
    assert!(error.to_string().contains("outside"), "{error}");
}

#[test]
fn times_shell_fixtures_in_alternating_order_and_records_logs() {
    let project = Project::new();
    let spec = SPEC
        .replace(
            "echo OK; touch started",
            "sleep 0.04; echo OK; echo A >> order",
        )
        .replace("\"echo OK\"", "\"sleep 0.06; echo OK; echo B >> order\"");
    fs::write(project.cwd.join("pair.toml"), spec).unwrap();
    let reply = project.call(&["pair", "pair.toml"], false).unwrap();
    let runs = reply.data["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 4);
    assert_eq!(
        fs::read_to_string(project.cwd.join("order")).unwrap(),
        "A\nB\nA\nB\n"
    );
    for (i, run) in runs.iter().enumerate() {
        assert_eq!(
            run["arm"],
            if i % 2 == 0 { "baseline" } else { "candidate" }
        );
        assert_eq!(run["round"], i / 2 + 1);
        assert!(run["wall_ms"].as_f64().unwrap() >= 40.0, "{run}");
        assert_eq!(run["bad"], false);
        for metric in [
            "load_start",
            "load_end",
            "mem_avail_kib",
            "swap_free_kib",
            "cpu_psi",
        ] {
            assert!(run.get(metric).unwrap().is_null(), "{metric}: {run}");
        }
        let log = project.state.join(run["log"].as_str().unwrap());
        assert_eq!(fs::read_to_string(log).unwrap(), "OK\n");
    }
}

#[test]
fn missing_host_metrics_leave_a_note_or_make_the_verdict_inconclusive() {
    let project = Project::new();
    fs::write(
        project.cwd.join("pair.toml"),
        format!("max_load = 0.0\n{SPEC}"),
    )
    .unwrap();
    let reply = project
        .call(&["pair", "pair.toml", "--rounds", "1"], false)
        .unwrap();
    assert_eq!(reply.data["host_metrics"], "unavailable");
    assert_eq!(
        reply.data["host_metrics_reason"],
        "sandboxed adapters cannot read host load"
    );
    assert_ne!(reply.data["verdict"], "inconclusive");
    assert_eq!(reply.data["notes"][0], "host load not measured");
    assert!(
        reply.text.contains("host load not measured"),
        "{}",
        reply.text
    );

    let spec = format!("require_host_metrics = true\n{SPEC}");
    fs::write(project.cwd.join("pair.toml"), spec).unwrap();
    let reply = project.call(&["pair", "pair.toml"], false).unwrap();
    assert_eq!(reply.exit_code, 3);
    assert_eq!(reply.data["verdict"], "inconclusive");
    for metric in ["load_start", "load_end", "mem_avail_kib", "swap_free_kib"] {
        assert!(reply.text.contains(metric), "{}", reply.text);
    }
}

#[test]
fn missing_success_marker_makes_the_pair_inconclusive() {
    let project = Project::new();
    let spec = SPEC.replacen("^OK$", "^NOT PRESENT$", 1);
    fs::write(project.cwd.join("pair.toml"), spec).unwrap();
    let reply = project
        .call(&["pair", "pair.toml", "--rounds", "1"], false)
        .unwrap();
    assert_eq!(reply.exit_code, 3);
    assert_eq!(reply.data["verdict"], "inconclusive");
    assert_eq!(reply.data["runs"][0]["bad"], true);
    assert!(reply.text.contains("baseline round 1"), "{}", reply.text);
    assert!(reply.text.contains("NOT PRESENT"), "{}", reply.text);
}

mod library {
    use std::collections::VecDeque;
    use std::time::Duration;

    use oxidepm_adapter_runs::timing::{
        pair, Arm, Clock, HostMetrics, LoadSource, PairResult, RunOutcome, RunRequest, Runner,
        Sample, Spec, Verdict,
    };

    use super::{io, Project, SPEC};

    #[derive(Default)]
    struct FakeClock {
        now: Duration,
        sleeps: Vec<Duration>,
    }

    impl Clock for FakeClock {
        fn now(&mut self) -> Duration {
            self.now
        }

        fn sleep(&mut self, duration: Duration) {
            self.sleeps.push(duration);
            self.now += duration;
        }
    }

    #[derive(Default)]
    struct FakeLoad {
        samples: VecDeque<Sample>,
        count: usize,
    }

    impl LoadSource for FakeLoad {
        fn sample(&mut self) -> Sample {
            self.count += 1;
            self.samples.pop_front().unwrap_or_else(quiet)
        }
    }

    fn quiet() -> Sample {
        Sample {
            load: Some(0.1),
            mem_avail_kib: Some(4096),
            swap_free_kib: Some(1024),
            cpu_psi: None,
        }
    }

    struct FakeRunner {
        times: VecDeque<u64>,
        order: Vec<(Arm, u32)>,
        timeout_run: Option<usize>,
    }

    impl Runner for FakeRunner {
        fn run(&mut self, request: RunRequest<'_>) -> io::Result<RunOutcome> {
            self.order.push((request.arm, request.round));
            assert_eq!(request.timeout, Duration::from_secs(4));
            Ok(RunOutcome {
                elapsed: Duration::from_millis(self.times.pop_front().unwrap()),
                failure: (self.timeout_run == Some(self.order.len())).then(|| "timed out".into()),
                log: None,
            })
        }
    }

    fn run(times: &[u64], load: &mut FakeLoad, timeout_run: Option<usize>) -> PairResult {
        let project = Project::new();
        let options = "max_load = 1.0\nsettle_secs = 1\nrequire_host_metrics = true\n";
        let spec = Spec::parse(format!("{options}{SPEC}").as_bytes(), &project.cwd)
            .unwrap()
            .with_rounds((times.len() / 2) as u32)
            .unwrap();
        let mut clock = FakeClock::default();
        let mut runner = FakeRunner {
            times: times.iter().copied().collect(),
            order: Vec::new(),
            timeout_run,
        };
        let result = pair(&spec, &mut clock, load, &mut runner);
        let expected: Vec<_> = (1..=(times.len() / 2) as u32)
            .flat_map(|round| [(Arm::Baseline, round), (Arm::Candidate, round)])
            .collect();
        assert_eq!(runner.order, expected);
        assert_eq!(load.count, times.len() * 2);
        assert_eq!(clock.sleeps, vec![Duration::from_secs(1); times.len() - 1]);
        result
    }

    #[test]
    fn compares_equal_slower_and_faster_runs() {
        for (times, expected, code) in [
            ([100, 100, 100, 100], Verdict::Noise, 0),
            ([100, 130, 100, 130], Verdict::RealSlower, 1),
            ([100, 70, 100, 70], Verdict::RealFaster, 0),
        ] {
            let result = run(&times, &mut FakeLoad::default(), None);
            assert_eq!(result.verdict, expected);
            assert_eq!(result.verdict.exit_code(), code);
            assert_eq!(result.host_metrics, HostMetrics::Available);
        }
    }

    #[test]
    fn treats_high_spread_and_overlapping_ranges_as_noise() {
        let result = run(
            &[70, 95, 100, 130, 145, 175],
            &mut FakeLoad::default(),
            None,
        );
        assert_eq!(result.verdict, Verdict::Noise);
        assert_eq!(result.threshold, Some(0.75));
        let result = run(
            &[100, 135, 100, 170, 135, 170],
            &mut FakeLoad::default(),
            None,
        );
        assert_eq!(result.verdict, Verdict::Noise);
        assert_eq!(result.notes, ["ranges overlap"]);
    }

    #[test]
    fn identifies_the_highest_load_and_the_end_of_its_run() {
        let mut load = FakeLoad {
            samples: [
                quiet(),
                quiet(),
                quiet(),
                Sample {
                    load: Some(3.0),
                    cpu_psi: Some(0.5),
                    ..quiet()
                },
            ]
            .into(),
            count: 0,
        };
        let result = run(&[100, 130], &mut load, None);
        assert_eq!(result.verdict, Verdict::Inconclusive);
        assert_eq!(
            result.reason.as_deref(),
            Some("candidate round 1 end load 3 exceeds max_load 1")
        );
        assert_eq!(result.runs[1].load_end, Some(3.0));
        assert_eq!(result.runs[1].cpu_psi_end, Some(0.5));
    }

    #[test]
    fn a_timeout_is_inconclusive() {
        let result = run(&[100, 130], &mut FakeLoad::default(), Some(2));
        assert_eq!(result.verdict, Verdict::Inconclusive);
        assert_eq!(
            result.reason.as_deref(),
            Some("candidate round 1: timed out")
        );
    }
}

#[test]
fn stores_and_shows_the_latest_private_result() {
    use std::os::unix::fs::PermissionsExt;

    let project = Project::new();
    project
        .call(&["pair", "pair.toml", "--rounds", "1"], false)
        .unwrap();
    let reply = project.call(&["pair", "pair.toml"], false).unwrap();
    let path = project.state.join("timing/build/last.json");
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let returned: serde_json::Value =
        serde_json::from_slice(&serde_json::to_vec(&reply.data).unwrap()).unwrap();
    assert_eq!(returned, saved);
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let shown = project.call(&["show", "build"], false).unwrap();
    let stored: oxidepm_adapter_runs::timing::PairResult = serde_json::from_value(saved).unwrap();
    assert_eq!(shown.data, serde_json::to_value(stored).unwrap());
    assert_eq!(shown.exit_code, reply.exit_code);
    assert_eq!(shown.data["runs"].as_array().unwrap().len(), 4);
    assert!(project.call(&["show", "../build"], false).is_err());
}
