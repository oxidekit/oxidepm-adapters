use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::SystemTime;

use oxidepm_core::{AppSpec, HealthCheck, Runtime};
use oxidepm_runtime_testkit::{core_bins, hex, wait_for, Adapter, Env, Package, Run};
use serde_json::{json, Value};

const OLD: &str = "#!/bin/sh\necho old > version-$1\nexec sleep 120\n";
const GOOD: &str = "#!/bin/sh\necho new > version-$1\nexec sleep 120\n";
const EXITS: &str = "#!/bin/sh\necho new > version-$1\nexit 7\n";
const UNHEALTHY: &str = "#!/bin/sh\necho unhealthy > version-$1\nexec sleep 120\n";
const UNKNOWN_ID: &str = "apr_00000000000000000000000000000000";
const BLOCKED: &str = "#!/bin/sh\necho new > version-$1\nif [ \"$1\" = second ] && [ -f hold-second ]; then\n    echo ready > wait-second\n    while [ -f hold-second ]; do sleep 0.05; done\nfi\nexec sleep 120\n";
const ROLLOUT: &[(&str, &str)] = &[("first", "first"), ("second", "second"), ("third", "third")];

struct Fixture {
    env: Env,
    cwd: PathBuf,
}

impl Fixture {
    fn new() -> Option<Self> {
        static PACKAGE: OnceLock<Package> = OnceLock::new();
        let package = PACKAGE.get_or_init(|| {
            Adapter::new(
                env!("CARGO_MANIFEST_DIR"),
                env!("CARGO_BIN_EXE_oxidepm-runs-upgrade"),
            )
            .package()
        });
        let env = Env::bare(&[]);
        let archive = env.dir.path().join("upgrade.tar.gz");
        fs::write(&archive, &package.archive).unwrap();
        let imported = env.cli_raw(&[
            "adapter",
            "import",
            archive.to_str().unwrap(),
            "--sha256",
            &package.archive_sha,
        ]);
        assert_eq!(imported.code, 0, "{}", imported.all());
        let enabled = env.cli_raw(&[
            "adapter",
            "enable",
            "runs-upgrade",
            "--accept",
            &package.fingerprint,
        ]);
        let unsupported = enabled.stderr.contains("requires the sandbox to enforce")
            || enabled.stderr.contains("this system cannot enforce");
        if std::env::var("OXIDEPM_TEST_LANDLOCK_ABI").as_deref() == Ok("8") {
            assert_ne!(enabled.code, 0, "{}", enabled.all());
            assert!(
                unsupported && enabled.stderr.contains("network"),
                "{}",
                enabled.all()
            );
            assert!(enabled.stderr.contains("abi 8"), "{}", enabled.all());
            assert_eq!(
                env.rpc(json!({"type": "daemon_status"}))["sandbox"]["landlock_abi"],
                8
            );
        }
        if enabled.code != 0 && unsupported {
            writeln!(
                io::stderr().lock(),
                "Skipping rolling upgrade fixture: {}",
                enabled.stderr.trim()
            )
            .unwrap();
            return None;
        }
        assert_eq!(
            enabled.code,
            0,
            "{}\n{}",
            enabled.all(),
            env.daemon_stderr()
        );
        let cwd = env.project();
        Some(Self { env, cwd })
    }

    fn app(&self, name: &str, opted_in: bool, protected: bool, health_check: bool) -> u32 {
        let check = format!("! grep -qx unhealthy version-{name}");
        self.app_with_check(name, opted_in, protected, health_check.then_some(&check))
    }

    fn app_with_check(
        &self,
        name: &str,
        opted_in: bool,
        protected: bool,
        check: Option<&str>,
    ) -> u32 {
        let target = self.cwd.join(name);
        fs::write(&target, OLD).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
        let mut spec = AppSpec::new(
            name.into(),
            Runtime::CMD,
            target.to_str().unwrap().into(),
            self.cwd.clone(),
        );
        spec.args.push(name.into());
        spec.protected = protected;
        spec.restart_policy.auto_restart = false;
        if opted_in {
            spec.adapters.insert("runs-upgrade".into(), json!({}));
        }
        if let Some(check) = check {
            spec.health_check = Some(HealthCheck {
                interval_secs: 1,
                timeout_secs: 1,
                retries: 1,
                start_period_secs: if check.contains("hold-second") { 20 } else { 0 },
                ..HealthCheck::script(check.to_owned())
            });
        }
        let started = self.env.rpc(json!({"type":"start", "spec":spec}));
        assert_eq!(started["type"], "started", "{started}");
        assert!(self.env.wait_state(name, "running"));
        self.env.wait_running(name)
    }

    fn spec(&self, artifact: &str, targets: &[(&str, &str)]) {
        fs::write(self.cwd.join("artifact"), artifact).unwrap();
        let mut spec = format!(
            "name = 'release'\nnew_sha256 = '{}'\ngate_secs = 25\nstable_secs = 1\n",
            hex(artifact.as_bytes())
        );
        for (app, target) in targets {
            spec.push_str(&format!(
                "[[instances]]\napp = '{app}'\ntarget = '{target}'\nartifact = 'artifact'\n"
            ));
        }
        fs::write(self.cwd.join("upgrade.toml"), spec).unwrap();
    }

    fn rolling(&self, options: &[&str]) -> Run {
        self.upgrade("rolling", options)
    }

    fn upgrade(&self, verb: &str, options: &[&str]) -> Run {
        self.env.cli_raw(
            &[
                &["--json", "runs-upgrade", verb, "upgrade.toml"][..],
                options,
            ]
            .concat(),
        )
    }

    fn approve(&self) -> String {
        self.approve_verb("rolling")
    }

    fn approve_verb(&self, verb: &str) -> String {
        let pending = result(self.upgrade(verb, &["--request"]));
        let id = pending["approval_id"].as_str().unwrap();
        let inbox = self.env.rpc(json!({"type":"approval.show", "id":id}));
        assert_eq!(inbox["approval"]["state"], "pending", "{inbox}");
        assert_eq!(inbox["approval"]["requester"], "adapter:runs-upgrade");
        assert_eq!(inbox["approval"]["kind"], "runs.upgrade");
        assert_eq!(inbox["approval"]["subject_sha256"], pending["plan_digest"]);
        if verb == "resume" {
            assert!(inbox["approval"]["subject"]
                .as_str()
                .unwrap()
                .contains("RESUME"));
        }
        approve_in_terminal(&self.env, id);
        id.into()
    }

    fn signal_during_second_start(&self, signal: libc::c_int) -> (String, Output) {
        self.app("first", true, false, false);
        self.app_with_check(
            "second",
            true,
            false,
            Some("test ! -f hold-second || test ! -f wait-second"),
        );
        self.app("third", true, false, false);
        self.spec(BLOCKED, ROLLOUT);
        let id = self.approve();
        let hold = self.cwd.join("hold-second");
        fs::write(&hold, "").unwrap();
        let before = self.env.adapter_pids();
        let child = Command::new(&core_bins().cli)
            .args([
                "--json",
                "runs-upgrade",
                "rolling",
                "upgrade.toml",
                "--approval",
                &id,
            ])
            .env("HOME", &self.env.home)
            .env("OXIDEPM_HOME", &self.env.home)
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let ready = wait_for(15, || self.cwd.join("wait-second").is_file());
        let candidates: Vec<_> = self
            .env
            .adapter_pids()
            .into_iter()
            .filter(|pid| !before.contains(pid))
            .collect();
        if !ready || candidates.len() != 1 {
            fs::remove_file(&hold).unwrap();
            let output = child.wait_with_output().unwrap();
            panic!("second app or adapter not ready: {candidates:?}, {output:?}");
        }
        // SAFETY: this is the adapter launched for this fixture's invocation.
        let sent = unsafe { libc::kill(candidates[0], signal) };
        let output = child.wait_with_output().unwrap();
        fs::remove_file(&hold).unwrap();
        assert_eq!(sent, 0);
        assert!(!output.status.success(), "{output:?}");
        assert!(self
            .journal()
            .iter()
            .any(|line| line["app"] == "second" && line["step"] == "swapped"));
        assert!(!self
            .journal()
            .iter()
            .any(|line| line["app"] == "second" && line["step"] == "gated"));
        (id, output)
    }

    fn journal_path(&self) -> PathBuf {
        self.env
            .adapter_state_dir("runs-upgrade")
            .join("runs-upgrade/release/journal.jsonl")
    }

    fn journal(&self) -> Vec<Value> {
        fs::read_to_string(self.journal_path())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn state(&self) -> Value {
        let records = self
            .env
            .adapter_state_dir("runs-upgrade")
            .join("runs/records.jsonl");
        let text = fs::read_to_string(records).unwrap();
        let final_record: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        final_record["state"].clone()
    }

    fn unchanged(&self, name: &str, pid: u32) {
        assert_eq!(
            hex(&fs::read(self.cwd.join(name)).unwrap()),
            hex(OLD.as_bytes())
        );
        assert_eq!(self.env.wait_running(name), pid);
        assert!(!self.cwd.join(format!("{name}.prev-release")).exists());
        assert!(!self.cwd.join(format!("{name}.new-release")).exists());
    }
}

fn result(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()))["result"]
        .clone()
}

fn refused(run: Run, reason: &str) {
    assert_ne!(run.code, 0, "{}", run.all());
    assert!(
        run.all().contains(reason),
        "expected {reason}: {}",
        run.all()
    );
}

fn steps(journal: &[Value]) -> Vec<&str> {
    journal
        .iter()
        .map(|line| line["step"].as_str().unwrap())
        .collect()
}

fn report(run: Run, code: i32, headline: &str, states: &[&str]) -> Value {
    assert_eq!(run.code, code, "{}", run.all());
    let data =
        serde_json::from_str::<Value>(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()));
    let result = &data["result"];
    assert_eq!(result["summary"], headline, "{}", run.all());
    let rows = result["instances"].as_array().unwrap();
    assert_eq!(rows.len(), states.len());
    for (row, state) in rows.iter().zip(states) {
        assert_eq!(row["state"], *state, "{row}");
        assert_eq!(row["old_sha8"].as_str().unwrap().len(), 8);
        assert_eq!(row["new_sha8"].as_str().unwrap().len(), 8);
        if *state == "pending" {
            assert!(
                matches!(row["app_state"].as_str(), Some("starting" | "running")),
                "{row}"
            );
        } else {
            assert_eq!(row["app_state"], "running");
        }
    }
    result.clone()
}

fn modified(fixture: &Fixture, name: &str) -> SystemTime {
    fs::metadata(fixture.cwd.join(name))
        .unwrap()
        .modified()
        .unwrap()
}

#[test]
fn status_reports_instances_in_gate_order_without_writing() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    for app in ["first", "second", "third", "current"] {
        fixture.app(app, true, false, false);
    }
    fs::write(fixture.cwd.join("current"), GOOD).unwrap();
    fixture.spec(
        GOOD,
        &[
            ("first", "first"),
            ("second", "second"),
            ("third", "third"),
            ("current", "current"),
        ],
    );
    let id = fixture.approve();
    let expected = ["upgraded", "upgraded", "upgraded", "skipped"];
    let execution = report(
        fixture.rolling(&["--approval", &id]),
        0,
        "ALL UPGRADED",
        &expected,
    );
    let journal = fixture.journal();
    for pair in ["first", "second", "third"].windows(2) {
        let passed = journal
            .iter()
            .position(|line| {
                line["app"] == pair[0] && line["step"] == "gated" && line["outcome"] == "pass"
            })
            .unwrap();
        let swapped = journal
            .iter()
            .position(|line| line["app"] == pair[1] && line["step"] == "swapped")
            .unwrap();
        assert!(passed < swapped);
    }
    let rows = execution["instances"].as_array().unwrap();
    for (row, app) in rows.iter().zip(["first", "second", "third", "current"]) {
        let old = if app == "current" { GOOD } else { OLD };
        assert_eq!(row["app"], app);
        assert_eq!(row["old_sha8"], &hex(old.as_bytes())[..8]);
        assert_eq!(row["new_sha8"], &hex(GOOD.as_bytes())[..8]);
    }
    let before = fs::read(fixture.journal_path()).unwrap();
    let before_mtime = fs::metadata(fixture.journal_path())
        .unwrap()
        .modified()
        .unwrap();
    let target_times = ["first", "second", "third", "current"].map(|name| modified(&fixture, name));
    let status = report(
        fixture
            .env
            .cli_raw(&["--json", "runs-upgrade", "status", "release"]),
        0,
        "ALL UPGRADED",
        &expected,
    );
    assert_eq!(status["instances"], execution["instances"]);
    assert_eq!(fs::read(fixture.journal_path()).unwrap(), before);
    assert_eq!(
        fs::metadata(fixture.journal_path())
            .unwrap()
            .modified()
            .unwrap(),
        before_mtime
    );
    assert_eq!(
        ["first", "second", "third", "current"].map(|name| modified(&fixture, name)),
        target_times
    );
    let text = fixture.env.cli_raw(&["runs-upgrade", "status", "release"]);
    assert_eq!(text.code, 0, "{}", text.all());
    assert_eq!(text.stdout.lines().next(), Some("ALL UPGRADED"));
}

#[test]
fn a_gate_failure_reports_the_unwritten_targets() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.app("first", true, false, false);
    fixture.app("second", true, false, true);
    let third = fixture.app("third", true, false, false);
    let before = modified(&fixture, "third");
    fixture.spec(
        UNHEALTHY,
        &[("first", "first"), ("second", "second"), ("third", "third")],
    );
    let id = fixture.approve();
    let expected = ["upgraded", "rolled_back", "untouched"];
    let headline = "PARTIAL: 1 upgraded, 1 rolled back, 1 untouched";
    let outcome = report(
        fixture.rolling(&["--approval", &id]),
        1,
        headline,
        &expected,
    );
    let status = report(
        fixture
            .env
            .cli_raw(&["--json", "runs-upgrade", "status", "release"]),
        1,
        headline,
        &expected,
    );
    assert_eq!(status["instances"], outcome["instances"]);
    fixture.unchanged("third", third);
    assert_eq!(modified(&fixture, "third"), before);
}

#[test]
fn interrupted_killed_rollout_resumes_with_a_fresh_approval_without_replacing_the_file() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (consumed, _) = fixture.signal_during_second_start(libc::SIGKILL);
    let first = fixture.env.wait_running("first");
    let second = fixture.env.wait_running("second");
    let second_mtime = modified(&fixture, "second");
    let third_mtime = modified(&fixture, "third");
    refused(fixture.rolling(&["--request"]), "resume");
    refused(fixture.rolling(&["--approval", &consumed]), "resume");
    refused(
        fixture.upgrade("resume", &["--approval", &consumed]),
        "consumed",
    );
    fixture.spec(GOOD, ROLLOUT);
    refused(fixture.upgrade("resume", &["--request"]), "new_sha256");
    fixture.spec(
        BLOCKED,
        &[("second", "second"), ("first", "first"), ("third", "third")],
    );
    refused(fixture.upgrade("resume", &["--request"]), "instances");
    fixture.spec(BLOCKED, ROLLOUT);
    assert_eq!(modified(&fixture, "third"), third_mtime);
    // A stopped append can leave a partial final line after the last durable event.
    let journal = fixture.journal_path();
    fs::OpenOptions::new()
        .append(true)
        .open(&journal)
        .unwrap()
        .write_all(b"{\"step\":")
        .unwrap();
    let torn = fs::read(&journal).unwrap();
    let status = fixture
        .env
        .cli_raw(&["--json", "runs-upgrade", "status", "release"]);
    assert_eq!(status.code, 1, "{}", status.all());
    assert_eq!(fs::read(&journal).unwrap(), torn);
    let id = fixture.approve_verb("resume");
    let states = ["upgraded", "upgraded", "upgraded"];
    report(
        fixture.upgrade("resume", &["--approval", &id]),
        0,
        "ALL UPGRADED",
        &states,
    );
    assert_eq!(fixture.env.wait_running("first"), first);
    assert_eq!(fixture.env.wait_running("second"), second);
    assert_eq!(modified(&fixture, "second"), second_mtime);
    let journal = fixture.journal();
    for app in ["first", "second", "third"] {
        assert_eq!(
            journal
                .iter()
                .filter(|line| line["app"] == app && line["step"] == "swapped")
                .count(),
            1
        );
    }
    let second_gate = journal
        .iter()
        .position(|line| line["app"] == "second" && line["outcome"] == "pass")
        .unwrap();
    let third_swap = journal
        .iter()
        .position(|line| line["app"] == "third" && line["step"] == "swapped")
        .unwrap();
    assert!(second_gate < third_swap);
}

#[test]
fn interrupted_resume_refuses_a_target_that_matches_neither_hash() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.signal_during_second_start(libc::SIGKILL);
    assert!(fixture.env.wait_state("second", "running"));
    let id = fixture.approve_verb("resume");
    fs::write(fixture.cwd.join("second"), "unexpected file").unwrap();
    let before = fs::read(fixture.journal_path()).unwrap();
    let run = fixture.upgrade("resume", &["--approval", &id]);
    assert_eq!(run.code, 1, "{}", run.all());
    assert!(
        run.all()
            .contains(fixture.cwd.join("second").to_str().unwrap()),
        "{}",
        run.all()
    );
    assert!(run.all().contains("second.prev-release"), "{}", run.all());
    assert_eq!(fs::read(fixture.journal_path()).unwrap(), before);
    assert_eq!(
        fixture.env.rpc(json!({"type":"approval.show", "id":id}))["approval"]["state"],
        "approved"
    );
    report(
        fixture
            .env
            .cli_raw(&["--json", "runs-upgrade", "status", "release"]),
        1,
        "FAILED",
        &["upgraded", "failed", "untouched"],
    );
}

#[test]
fn interrupted_stop_signal_records_the_interruption_and_reports_partial_progress() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (_, output) = fixture.signal_during_second_start(libc::SIGTERM);
    let run = Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    };
    let states = ["upgraded", "pending", "untouched"];
    let headline = "PARTIAL: 1 upgraded, 0 rolled back, 1 untouched";
    report(run, 1, headline, &states);
    assert_eq!(fixture.journal().last().unwrap()["step"], "interrupted");
    report(
        fixture
            .env
            .cli_raw(&["--json", "runs-upgrade", "status", "release"]),
        1,
        headline,
        &states,
    );
    refused(fixture.rolling(&["--request"]), "resume");
}

#[test]
fn good_version_passes_and_keeps_the_previous_file() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let pid = fixture.app("worker", true, false, false);
    fixture.spec(GOOD, &[("worker", "worker")]);
    let id = fixture.approve();
    let outcome = result(fixture.rolling(&["--approval", &id]));
    assert_eq!(outcome["state"], "passed");
    assert_ne!(fixture.env.wait_running("worker"), pid);
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("version-worker"))
            .unwrap()
            .trim(),
        "new"
    );
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("worker")).unwrap(),
        GOOD
    );
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("worker.prev-release")).unwrap(),
        OLD
    );
    assert_eq!(
        fs::metadata(fixture.cwd.join("worker"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
    assert_eq!(fixture.state(), "passed");
    let journal = fixture.journal();
    assert_eq!(
        steps(&journal),
        [
            "started",
            "planned",
            "swapped",
            "restarting",
            "restarted",
            "gated"
        ]
    );
    assert_eq!(journal[5]["outcome"], "pass");
    assert_eq!(journal[5]["gate"], "process-only");
    let status = result(
        fixture
            .env
            .cli_raw(&["--json", "runs-upgrade", "status", "release"]),
    );
    assert_eq!(status["last"]["step"], "gated");
    assert_eq!(status["last"]["outcome"], "pass");
}

#[test]
fn exiting_version_is_rolled_back() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.app("worker", true, false, false);
    fixture.spec(EXITS, &[("worker", "worker")]);
    let id = fixture.approve();
    refused(fixture.rolling(&["--approval", &id]), "rolled_back");
    assert_rolled_back(&fixture, "worker");
    refused(fixture.rolling(&["--approval", &id]), "consumed");
}

#[test]
fn a_failed_health_command_rolls_back_and_stops_the_rollout() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.app("first", true, false, false);
    fixture.app("second", true, false, true);
    let third = fixture.app("third", true, false, false);
    // Only the second app has a health check that rejects this otherwise running artifact.
    fixture.spec(
        UNHEALTHY,
        &[("first", "first"), ("second", "second"), ("third", "third")],
    );
    let id = fixture.approve();
    refused(fixture.rolling(&["--approval", &id]), "rolled_back");
    assert_rolled_back(&fixture, "second");
    fixture.unchanged("third", third);
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("first")).unwrap(),
        UNHEALTHY
    );
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("first.prev-release")).unwrap(),
        OLD
    );
    let journal = fixture.journal();
    assert_eq!(journal.len(), 14);
    assert_eq!(journal[5]["app"], "first");
    assert_eq!(journal[5]["outcome"], "pass");
    assert_eq!(journal[10]["app"], "second");
    assert_eq!(journal[10]["gate"], "health");
    assert_eq!(journal[13]["gate"], "health");
}

fn assert_rolled_back(fixture: &Fixture, app: &str) {
    assert!(fixture.env.wait_state(app, "running"));
    assert!(wait_for(3, || {
        fs::read_to_string(fixture.cwd.join(format!("version-{app}")))
            .is_ok_and(|marker| marker.trim() == "old")
    }));
    assert_eq!(
        hex(&fs::read(fixture.cwd.join(app)).unwrap()),
        hex(OLD.as_bytes())
    );
    assert!(!fixture.cwd.join(format!("{app}.prev-release")).exists());
    assert_eq!(fixture.state(), "rolled_back");
    let journal = fixture.journal();
    let tail = &journal[journal.len() - 8..];
    assert_eq!(
        steps(tail),
        [
            "planned",
            "swapped",
            "restarting",
            "restarted",
            "gated",
            "rollback_restarting",
            "rollback_restarted",
            "rolled_back"
        ]
    );
    assert_eq!(tail[4]["outcome"], "fail");
}

#[test]
fn plans_and_missing_or_mismatched_approvals_leave_the_app_alone() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let pid = fixture.app("worker", true, false, false);
    fixture.spec(GOOD, &[("worker", "worker")]);
    let plan = result(fixture.rolling(&[]));
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["instances"][0]["old_sha256"], hex(OLD.as_bytes()));
    fixture.unchanged("worker", pid);
    assert!(!fixture.journal_path().exists());
    refused(fixture.rolling(&["--approval"]), "Usage");
    refused(
        fixture.rolling(&["--approval", UNKNOWN_ID]),
        "E_APPROVAL_NOT_FOUND",
    );
    let id = fixture.approve();
    fixture.spec(UNHEALTHY, &[("worker", "worker")]);
    refused(fixture.rolling(&["--approval", &id]), "E_APPROVAL_CONFLICT");
    assert_eq!(
        fixture.env.rpc(json!({"type":"approval.show", "id":id}))["approval"]["state"],
        "approved"
    );
    fixture.unchanged("worker", pid);
    assert!(!fixture.journal_path().exists());
}

#[test]
fn live_approval_commands_refuse_dry_runs_and_nonhuman_actors() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let pid = fixture.app("worker", true, false, false);
    fixture.spec(GOOD, &[("worker", "worker")]);
    let dry = fixture.env.cli_raw(&[
        "--json",
        "--dry-run",
        "runs-upgrade",
        "rolling",
        "upgrade.toml",
        "--request",
    ]);
    refused(dry, "require a live invocation");
    let result = Command::new(&core_bins().cli)
        .args([
            "--json",
            "runs-upgrade",
            "rolling",
            "upgrade.toml",
            "--request",
        ])
        .env("OXIDEPM_ACTOR", "ai:fixture")
        .env("HOME", &fixture.env.home)
        .env("OXIDEPM_HOME", &fixture.env.home)
        .current_dir(&fixture.cwd)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let error = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!result.status.success(), "{error}");
    assert!(
        error.contains("E_POLICY_DENIED") || error.contains("only a person"),
        "{error}"
    );
    fixture.unchanged("worker", pid);
    assert!(!fixture.journal_path().exists());
}

#[test]
fn preflight_refuses_unconfined_linked_wrong_and_shared_targets() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let pid = fixture.app("worker", true, false, false);
    fixture.spec(GOOD, &[("worker", "/bin/sh")]);
    refused(fixture.rolling(&[]), "outside the base directory");
    symlink("worker", fixture.cwd.join("link")).unwrap();
    fixture.spec(GOOD, &[("worker", "link")]);
    refused(fixture.rolling(&[]), "symlink");
    fixture.spec(GOOD, &[("worker", "worker")]);
    fs::write(fixture.cwd.join("artifact"), EXITS).unwrap();
    refused(fixture.rolling(&[]), "artifact SHA-256");
    let other = fixture.app("other", true, false, false);
    fixture.spec(GOOD, &[("worker", "worker"), ("other", "worker")]);
    refused(
        fixture.rolling(&[]),
        "instances that share one file cannot be upgraded one at a time",
    );
    fixture.unchanged("worker", pid);
    fixture.unchanged("other", other);
}

#[test]
fn preflight_refuses_protected_and_unenrolled_apps() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let protected = fixture.app("protected", true, true, false);
    let unenrolled = fixture.app("unenrolled", false, false, false);
    fixture.spec(GOOD, &[("protected", "protected")]);
    refused(fixture.rolling(&["--request"]), "protected");
    fixture.spec(GOOD, &[("unenrolled", "unenrolled")]);
    refused(fixture.rolling(&["--request"]), "has not opted in");
    fixture.unchanged("protected", protected);
    fixture.unchanged("unenrolled", unenrolled);
    assert!(!fixture.journal_path().exists());
}

#[test]
fn preflight_marks_identical_targets_and_refuses_existing_backups() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let pid = fixture.app("worker", true, false, false);
    fixture.spec(OLD, &[("worker", "worker")]);
    assert_eq!(
        result(fixture.rolling(&[]))["instances"][0]["skipped"],
        true
    );
    fixture.unchanged("worker", pid);
    fs::write(fixture.cwd.join("worker.prev-release"), "backup").unwrap();
    refused(fixture.rolling(&[]), "runs-upgrade status release");
}

fn approve_in_terminal(env: &Env, id: &str) {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: the two outputs are valid and the optional inputs are null.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0);
    // SAFETY: openpty returned two new descriptors that these files now own.
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    let mut command = Command::new(&core_bins().cli);
    command
        .args(["approvals", "approve", id])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env_remove("OXIDEPM_ACTOR")
        .current_dir(env.project())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave))
        .stderr(Stdio::piped());
    // SAFETY: these system calls attach the child's stdin as its controlling terminal.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    master.write_all(b"approve\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
