use std::fs;
use std::io;
use std::path::PathBuf;

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::verbs::{execute, Reply};
use serde_json::Value;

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
        Self {
            _root: root,
            cwd,
            state,
        }
    }

    fn try_call(&self, argv: &[&str], dry_run: bool) -> io::Result<Reply> {
        execute(
            &self.state,
            &InvokeParams {
                verb: "runs-flaky".into(),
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

    fn call(&self, argv: &[&str]) -> Reply {
        self.try_call(argv, false).unwrap()
    }

    fn scan(&self, name: &str, runs: &str, script: &str) -> Reply {
        self.call(&["scan", name, "--runs", runs, "--", "sh", "-c", script])
    }
}

const FLUCTUATES: &str = "n=0; if [ -f counter ]; then read -r n < counter; fi; n=$((n + 1)); printf '%s\\n' \"$n\" > counter; case $(((n - 1) % 10 + 1)) in 2|5|9) echo 'test sample ... FAILED'; exit 1;; *) echo 'test sample ... ok';; esac";

fn result<'a>(reply: &'a Reply, name: &str) -> &'a Value {
    let tests = reply.data["tests"].as_array().unwrap();
    tests.iter().find(|t| t["name"] == name).unwrap()
}

#[test]
fn dry_run_plans_the_command_and_creates_no_state() {
    let project = Project::new();
    let reply = project
        .try_call(
            &[
                "scan",
                "fixture",
                "--runs",
                "2",
                "--",
                "sh",
                "-c",
                "touch unexpected",
            ],
            true,
        )
        .unwrap();
    assert_eq!(reply.exit_code, 0);
    assert_eq!(reply.data["runs"], 2);
    assert_eq!(reply.data["dry_run"], true);
    assert!(!project.cwd.join("unexpected").exists());
    assert!(!project.state.join("flaky").exists());
}

#[test]
fn identifies_a_test_failing_six_of_twenty_runs() {
    let project = Project::new();
    let reply = project.scan("fixture", "20", FLUCTUATES);
    assert_eq!(reply.exit_code, 1, "{}", reply.text);
    let result = result(&reply, "sample");
    assert_eq!(result["verdict"], "flaky");
    assert_eq!(result["pass_rate"], 0.70);
    assert_eq!(
        result["failed_runs"],
        serde_json::json!([2, 5, 9, 12, 15, 19])
    );
    assert_eq!(
        fs::read_to_string(project.cwd.join("counter")).unwrap(),
        "20\n"
    );
}

#[test]
fn labels_consistent_failures_and_regressions_between_scans() {
    let project = Project::new();
    let failed = "echo 'test sample ... FAILED'; exit 1";
    let reply = project.scan("always-fails", "2", failed);
    assert_eq!(result(&reply, "sample")["verdict"], "consistent");
    assert_eq!(reply.exit_code, 1);

    let prior = project.scan("regression", "2", "echo 'test sample ... ok'");
    assert_eq!(result(&prior, "sample")["verdict"], "pass");
    assert_eq!(prior.exit_code, 0);
    let next = project.scan("regression", "2", failed);
    assert_eq!(result(&next, "sample")["verdict"], "new-regression");
    assert_eq!(next.exit_code, 1);
    let history = project.call(&["history", "regression", "--last", "2"]);
    assert_eq!(history.data["scans"].as_array().unwrap().len(), 2);
}

#[test]
fn a_known_failure_stops_being_excused_after_expiry() {
    let project = Project::new();
    let tomorrow = chrono::Utc::now()
        .date_naive()
        .succ_opt()
        .unwrap()
        .to_string();
    let entry = |expires| {
        project.call(&[
            "known",
            "add",
            "fixture",
            "sample",
            "--reason",
            "intermittent fixture",
            "--expires",
            expires,
        ])
    };
    assert_eq!(entry(&tomorrow).exit_code, 0);
    let excused = project.scan("fixture", "3", FLUCTUATES);
    assert_eq!(result(&excused, "sample")["verdict"], "excused");
    assert_eq!(excused.exit_code, 0);
    assert_eq!(entry("2000-01-01").exit_code, 0);
    let expired = project.scan("fixture", "3", FLUCTUATES);
    assert_eq!(result(&expired, "sample")["verdict"], "flaky");
    assert_eq!(result(&expired, "sample")["expired"], true);
    assert_eq!(expired.exit_code, 1);
    let list = project.call(&["known", "list", "fixture"]);
    assert_eq!(list.data["known"][0]["test"], "sample");
    assert!(project
        .try_call(
            &[
                "known",
                "add",
                "fixture",
                "sample",
                "--reason",
                "too far",
                "--expires",
                "9999-01-01"
            ],
            false
        )
        .is_err());
    assert_eq!(
        project
            .call(&["known", "remove", "fixture", "sample"])
            .exit_code,
        0
    );
    assert_eq!(
        project.call(&["known", "list", "fixture"]).data["known"],
        serde_json::json!([])
    );
}

#[test]
fn missing_results_are_unparsed_and_fail_the_scan() {
    let project = Project::new();
    let reply = project.scan("fixture", "2", "echo 'plain command output'");
    assert_eq!(reply.data["unparsed"], 2);
    assert_eq!(reply.exit_code, 1);
}

#[test]
fn a_total_budget_stops_the_scan_before_it_completes() {
    let project = Project::new();
    let reply = project.call(&[
        "scan",
        "fixture",
        "--runs",
        "4",
        "--budget",
        "1",
        "--timeout",
        "20",
        "--",
        "sh",
        "-c",
        "printf 'test sample ... ok\\n'; exec sleep 10",
    ]);
    assert_eq!(reply.data["runs_done"], 1, "{}", reply.text);
    assert_eq!(reply.data["incomplete"], true);
    assert_eq!(reply.exit_code, 1);
}

#[test]
fn library_scan_accepts_results_from_a_caller_runner() {
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use oxidepm_adapter_runs::caps::Ended;
    use oxidepm_adapter_runs::flaky::{scan, Config, Parsed, Run, Runner, TestResult, Verdict};

    struct Fixture(Cell<u16>);

    impl Runner for Fixture {
        fn run(&self, timeout: Duration, deadline: Instant) -> io::Result<Run> {
            assert_eq!(timeout, Duration::from_secs(5));
            assert!(deadline > Instant::now());
            let run = self.0.get() + 1;
            self.0.set(run);
            let status = if run == 2 {
                TestResult::Fail
            } else {
                TestResult::Pass
            };
            Ok(Run {
                ended: Ended::Exited(i32::from(status == TestResult::Fail)),
                output: Parsed {
                    tests: BTreeMap::from([("library fixture".into(), status)]),
                    limited: false,
                },
            })
        }
    }

    let runner = Fixture(Cell::new(0));
    let config = Config::new(3, Duration::from_secs(5), Duration::from_secs(10)).unwrap();
    let result = scan(&config, &runner).unwrap();
    assert_eq!(runner.0.get(), 3);
    assert_eq!(result.tests[0].verdict, Verdict::Flaky);
    assert_eq!(result.tests[0].failed_runs, [2]);
    assert!(!result.passed());
}
