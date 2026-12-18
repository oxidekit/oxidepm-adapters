use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::record::{State, Store};
use oxidepm_adapter_runs::verbs::{execute, Reply};
use oxidepm_runtime_testkit::{hex, wait_for, Adapter, Env};
use serde_json::Value;

fn row(id: &str, script: &str, timeout: u64, area: &str) -> String {
    let argv = serde_json::to_string(&["sh", "-c", script]).unwrap();
    format!(
        "\n[[rows]]\nid = '{id}'\nargv = {argv}\ntimeout_secs = {timeout}\npass_line = '^OK$'\n{area}\n"
    )
}

fn spec(cwd: &Path, name: &str, settings: &str, rows: &[String]) -> String {
    let source = format!("name = '{name}'\n{settings}{}", rows.concat());
    fs::write(cwd.join(format!("{name}.toml")), &source).unwrap();
    source
}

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

    fn run(&self, args: &[&str]) -> Reply {
        self.run_from(args, &self.cwd)
    }

    fn run_from(&self, args: &[&str], cwd: &Path) -> Reply {
        self.try_run_from(args, cwd).unwrap()
    }

    fn try_run_from(&self, args: &[&str], cwd: &Path) -> std::io::Result<Reply> {
        execute(
            &self.state,
            &InvokeParams {
                verb: "runs-campaign".into(),
                cwd: cwd.to_str().unwrap().into(),
                argv: args.iter().map(|arg| (*arg).into()).collect(),
                dry_run: false,
                actor: ActorView {
                    class: "cli".into(),
                    label: "fixture".into(),
                },
                tty: false,
            },
        )
    }

    fn last(&self, name: &str) -> oxidepm_adapter_runs::record::Record {
        Store::open(&self.state)
            .unwrap()
            .runs(Some(name))
            .unwrap()
            .remove(0)
    }

    fn assert_report(&self, name: &str, verdict: &str) -> Reply {
        let reply = self.run(&["report", name]);
        assert_eq!(reply.exit_code, 0, "{}", reply.text);
        assert_eq!(reply.text.lines().next(), Some(verdict), "{}", reply.text);
        assert_eq!(reply.data["verdict"], verdict);
        assert_eq!(self.run(&["status", name]).data, reply.data);
        if verdict != "paused" {
            let path = reply.data["summary"].as_str().unwrap();
            let checksum = hex(&fs::read(self.state.join(path)).unwrap());
            assert_eq!(reply.data["summary_sha256"], checksum);
            assert!(reply.text.contains(&checksum));
        }
        reply
    }
}

#[test]
fn resume_refuses_changed_spec_and_directory() {
    let project = Project::new();
    let old = spec(&project.cwd, "checks", "", &[row("one", "echo OK", 15, "")]);
    let paused = project.run(&["start", "checks.toml", "--budget", "1"]);
    assert_eq!(paused.data["status"], "paused");
    let other = tempfile::tempdir().unwrap();
    let changed_cwd = project.run_from(&["resume", "checks"], other.path());
    assert_eq!(changed_cwd.exit_code, 3);
    assert!(
        changed_cwd.text.contains("scope differs"),
        "{}",
        changed_cwd.text
    );
    let new = spec(
        &project.cwd,
        "checks",
        "",
        &[row("one", "echo WRONG", 15, "")],
    );
    let changed = project.run(&["resume", "checks"]);
    assert_eq!(changed.exit_code, 3);
    assert_eq!(
        changed.text.trim(),
        format!(
            "scope changed: the spec file differs from the one the campaign started with (old {}, new {}); start a new campaign name to run a different list",
            &hex(old.as_bytes())[..8], &hex(new.as_bytes())[..8]
        )
    );
    fs::write(project.cwd.join("checks.toml"), old).unwrap();
    assert_eq!(project.run(&["resume", "checks"]).data["status"], "passed");
}

#[test]
fn resume_keeps_a_completed_row_when_its_state_write_was_interrupted() {
    let project = Project::new();
    spec(
        &project.cwd,
        "checks",
        "",
        &[
            row("one", "echo one >> order; echo OK", 2, ""),
            row("two", "echo two >> order; echo OK", 10, ""),
        ],
    );
    let paused = project.run(&["start", "checks.toml", "--budget", "2"]);
    assert_eq!(paused.data["rows"][0]["status"], "passed");
    let path = project.state.join("runs/campaigns/checks/state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["status"] = "active".into();
    state["spent_secs"] = 0.into();
    state["rows"][0]["status"] = "running".into();
    state["rows"][0]["ended_ms"] = Value::Null;
    state["rows"][0]["summary"] = Value::Null;
    fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    let reply = project.run(&["resume", "checks"]);
    assert_eq!(reply.data["status"], "passed", "{}", reply.text);
    assert_eq!(reply.data["spent_secs"], 2);
    assert_eq!(
        fs::read_to_string(project.cwd.join("order")).unwrap(),
        "one\ntwo\n"
    );
}

fn daemon() -> Env {
    let mut env = Env::bare(&[]);
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-runs"),
    ));
    env
}

fn signal(pid: i32, number: i32) -> bool {
    assert!(pid > 0);
    // SAFETY: these PIDs come from the fixture or its daemon's adapter list.
    unsafe { libc::kill(pid, number) == 0 }
}

fn process_is_running(pid: i32) -> bool {
    assert!(pid > 0);
    // SAFETY: pidfd_open takes a positive fixture PID and no flags.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return false;
    }
    // SAFETY: pidfd_open returned a new descriptor that this test owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll checks one initialized descriptor without waiting.
    unsafe { libc::poll(&mut poll, 1, 0) == 0 }
}

#[test]
fn killed_adapter_requires_explicit_rerun_of_the_interrupted_row() {
    let env = daemon();
    let cwd = env.project();
    spec(
        &cwd,
        "checks",
        "",
        &[
            row("first", "echo first >> order; echo OK", 10, ""),
            row(
                "second",
                "if [ ! -e first-attempt ]; then touch first-attempt; echo $$ > row.pid; exec sleep 35; fi; echo second >> order; echo OK",
                40,
                "",
            ),
        ],
    );
    let adapter_pids_before = env.adapter_pids();
    let (killed, pid, start) = std::thread::scope(|scope| {
        let start = scope.spawn(|| env.cli_raw(&["runs-campaign", "start", "checks.toml"]));
        let mut adapter_pid = None;
        let ready = wait_for(15, || {
            if fs::read_to_string(cwd.join("row.pid"))
                .ok()
                .and_then(|pid| pid.trim().parse::<i32>().ok())
                .is_none()
            {
                return false;
            }
            let pids = env.adapter_pids();
            adapter_pid = pids
                .into_iter()
                .find(|pid| !adapter_pids_before.contains(pid));
            adapter_pid.is_some()
        });
        let pid = fs::read_to_string(cwd.join("row.pid"))
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let killed = ready && signal(adapter_pid.unwrap(), libc::SIGKILL);
        if !killed {
            if let Some(pid) = pid {
                signal(pid, libc::SIGTERM);
            }
        }
        (killed, pid, start.join().unwrap())
    });
    assert!(killed, "{}\n{}", start.all(), env.daemon_stderr());
    assert_ne!(start.code, 0, "{}", start.all());
    let pid = pid.expect("the row wrote its own PID");
    let refused = env.cli_raw(&["runs-campaign", "resume", "checks"]);
    let alive = process_is_running(pid);
    let cleaned = alive && signal(pid, libc::SIGKILL);
    assert!(
        alive && cleaned,
        "row no longer alive after adapter death: {}",
        refused.all()
    );
    assert_eq!(refused.code, 3, "{}", refused.all());
    assert!(refused.all().contains(&format!(
        "row second was interrupted and may have left processes (pgid {pid}); check `oxidepm reap --all --list`, then resume with --rerun-interrupted"
    )), "{}", refused.all());

    let store = Store::open(&env.adapter_state_dir("runs")).unwrap();
    assert_eq!(store.runs(Some("checks")).unwrap()[0].state, State::Aborted);
    let resumed = env.cli_raw(&[
        "--json",
        "runs-campaign",
        "resume",
        "checks",
        "--rerun-interrupted",
    ]);
    assert_eq!(resumed.code, 0, "{}", resumed.all());
    assert_eq!(
        fs::read_to_string(cwd.join("order")).unwrap(),
        "first\nsecond\n"
    );
    let data: Value = serde_json::from_str(&resumed.stdout).unwrap();
    assert_eq!(data["result"]["verdict"], "PASS");
    assert_eq!(store.runs(Some("checks")).unwrap().len(), 3);
}

#[test]
fn stop_ends_the_live_row_and_is_idempotent() {
    let env = daemon();
    let cwd = env.project();
    spec(
        &cwd,
        "checks",
        "",
        &[row(
            "one",
            "echo $$ > row.pid; while [ ! -e release ]; do sleep 0.02; done; echo OK",
            20,
            "",
        )],
    );
    let (stopped, start) = std::thread::scope(|scope| {
        let start =
            scope.spawn(|| env.cli_raw(&["runs-campaign", "start", "checks.toml", "--json"]));
        let ready = wait_for(10, || {
            fs::read_to_string(cwd.join("row.pid")).is_ok_and(|s| !s.trim().is_empty())
        });
        let stopped = ready.then(|| env.cli_raw(&["runs-campaign", "stop", "checks"]));
        if stopped.as_ref().is_none_or(|reply| reply.code != 0) {
            fs::write(cwd.join("release"), "").unwrap();
        }
        (stopped, start.join().unwrap())
    });
    let stopped = stopped.expect("row started");
    assert_eq!(stopped.code, 0, "{}", stopped.all());
    let data: Value = serde_json::from_str(&start.stdout).unwrap();
    assert_eq!(data["result"]["status"], "stopped", "{}", start.all());
    assert_eq!(data["result"]["rows"][0]["status"], "aborted");
    let store = Store::open(&env.adapter_state_dir("runs")).unwrap();
    assert_eq!(store.runs(Some("checks")).unwrap()[0].state, State::Aborted);
    let pid = fs::read_to_string(cwd.join("row.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!signal(pid, 0));
    let stopped_again = env.cli_raw(&["runs-campaign", "stop", "checks", "--json"]);
    let data: Value = serde_json::from_str(&stopped_again.stdout).unwrap();
    assert_eq!(stopped_again.code, 0, "{}", stopped_again.all());
    assert_eq!(data["result"]["status"], "stopped");
    assert_eq!(env.cli_raw(&["runs-campaign", "resume", "checks"]).code, 3);
    let report = env.cli_raw(&["runs-campaign", "report", "checks"]);
    assert_eq!(
        report.stdout.lines().next(),
        Some("STOPPED"),
        "{}",
        report.all()
    );
}

#[test]
fn stop_marks_a_paused_campaign_stopped() {
    let project = Project::new();
    spec(
        &project.cwd,
        "checks",
        "",
        &[row("one", "touch ran; echo OK", 10, "")],
    );
    project.run(&["start", "checks.toml", "--budget", "1"]);
    project.assert_report("checks", "paused");
    assert_eq!(project.run(&["stop", "checks"]).data["status"], "stopped");
    assert!(!project.cwd.join("ran").exists());
    project.assert_report("checks", "STOPPED");
}

#[test]
fn wall_cap_records_the_row_that_cannot_start() {
    let project = Project::new();
    spec(
        &project.cwd,
        "checks",
        "total_wall_secs = 3\n",
        &[
            row("one", "echo OK", 2, ""),
            row("two", "touch ran; echo OK", 3, ""),
        ],
    );
    project.run(&["start", "checks.toml", "--budget", "2"]);
    let capped = project.run(&["step", "checks"]);
    assert_eq!(capped.data["status"], "capped", "{}", capped.text);
    assert_eq!(capped.data["reason"], "wall cap");
    assert_eq!(capped.data["rows"][1]["started_ms"], Value::Null);
    assert!(!project.cwd.join("ran").exists());
    let last = project.last("checks");
    assert_eq!(last.state, State::Capped);
    assert_eq!(last.detail["reason"], "wall cap");
    assert_eq!(last.detail["row"], "two");
    assert!(project
        .assert_report("checks", "CAPPED")
        .text
        .contains("two capped"));
    assert_eq!(project.run(&["resume", "checks"]).exit_code, 3);
}

#[test]
fn money_cap_carries_over_and_ends_a_running_row() {
    let project = Project::new();
    spec(
        &project.cwd,
        "checks",
        "[money]\ncap = 2\nunit_cost = 1\nunit_secs = 1\n",
        &[
            row("one", "echo OK", 2, ""),
            row("two", "exec sleep 8", 10, ""),
            row("three", "touch ran; echo OK", 10, ""),
        ],
    );
    let paused = project.run(&["start", "checks.toml", "--budget", "2"]);
    assert_eq!(paused.data["spent_units"], 1);
    let capped = project.run(&["step", "checks"]);
    assert_eq!(capped.data["reason"], "money cap", "{}", capped.text);
    let last = project.last("checks");
    assert_eq!(last.state, State::Capped);
    assert_eq!(last.detail["reason"], "money cap");
    assert_eq!(last.detail["spent"], 1);
    assert_eq!(last.run.caps.money.unwrap().cap, 1);
    assert_eq!(capped.data["spent_units"], 2);
    assert!(!project.cwd.join("ran").exists());
}

#[test]
fn only_filters_areas_and_labels_the_final_coverage() {
    let project = Project::new();
    let rows = [
        row("kernel", "echo OK", 10, "area = 'core'"),
        row("manual", "touch docs-ran; echo OK", 10, "area = 'docs'"),
    ];
    let areas = "areas = ['core', 'docs']\n";
    spec(&project.cwd, "subset", areas, &rows);
    let subset = project.run(&["start", "subset.toml", "--only", "core"]);
    assert_eq!(subset.data["verdict"], "PARTIAL PASS", "{}", subset.text);
    assert_eq!(subset.data["rows"][1]["status"], "skipped");
    assert!(!project.cwd.join("docs-ran").exists());
    project.assert_report("subset", "PARTIAL PASS");

    spec(&project.cwd, "all", areas, &rows);
    assert_eq!(project.run(&["start", "all.toml"]).data["verdict"], "PASS");
    assert!(project.cwd.join("docs-ran").exists());
    project.assert_report("all", "PASS");
    assert_eq!(project.run(&["resume", "all"]).exit_code, 3);
}

#[test]
fn resume_filters_pending_rows_and_refuses_undeclared_areas() {
    let project = Project::new();
    spec(
        &project.cwd,
        "checks",
        "areas = ['core', 'docs']\n",
        &[
            row("one", "echo OK", 10, "area = 'core'"),
            row("two", "touch ran; echo OK", 10, "area = 'docs'"),
        ],
    );
    project.run(&["start", "checks.toml", "--budget", "1"]);
    let bad = project
        .try_run_from(&["resume", "checks", "--only", "other"], &project.cwd)
        .unwrap_err();
    assert!(bad.to_string().contains("area"), "{bad}");
    let resumed = project.run(&["resume", "checks", "--only", "core"]);
    assert_eq!(resumed.data["verdict"], "PARTIAL PASS");
    assert!(!project.cwd.join("ran").exists());
}

#[test]
fn row_records_the_live_group_sweep() {
    let project = Project::new();
    spec(
        &project.cwd,
        "checks",
        "",
        &[row("one", "sleep 20 & echo OK", 10, "")],
    );
    assert_eq!(project.run(&["start", "checks.toml"]).exit_code, 0);
    let detail = project.last("checks").detail;
    assert_eq!(detail["group_swept"], true);
    assert!(detail["group_signals"]
        .as_array()
        .unwrap()
        .contains(&Value::from("SIGTERM")));
}

#[test]
fn protects_existing_files_and_allows_new_files() {
    let project = Project::new();
    let evidence = project.cwd.join("evidence");
    fs::create_dir(&evidence).unwrap();
    fs::write(evidence.join("saved"), "original").unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("file"), "outside").unwrap();
    symlink(outside.path(), evidence.join("link")).unwrap();
    spec(
        &project.cwd,
        "lost",
        "protect = ['evidence']\n",
        &[row("one", "rm evidence/saved; echo OK", 10, "")],
    );
    let failed = project.run(&["start", "lost.toml"]);
    assert_eq!(failed.data["status"], "failed", "{}", failed.text);
    let report = project.assert_report("lost", "FAIL");
    assert!(report.text.contains("protected_path_changed"));
    assert!(report.data["rows"][0]["summary"]["text"]
        .as_str()
        .unwrap()
        .contains("evidence/saved"));
    assert_eq!(project.run(&["resume", "lost"]).exit_code, 3);

    spec(
        &project.cwd,
        "added",
        "protect = ['evidence']\n",
        &[row("one", "touch evidence/new; echo OK", 10, "")],
    );
    assert_eq!(
        project.run(&["start", "added.toml"]).data["verdict"],
        "PASS"
    );
    spec(
        &project.cwd,
        "linked",
        "protect = ['evidence']\n",
        &[row(
            "one",
            "printf changed > evidence/link/file; echo OK",
            10,
            "",
        )],
    );
    assert_eq!(
        project.run(&["start", "linked.toml"]).data["verdict"],
        "PASS"
    );

    fs::write(evidence.join("saved"), "original").unwrap();
    spec(
        &project.cwd,
        "modified",
        "protect = ['evidence']\n",
        &[row(
            "one",
            "printf replacement > evidence/saved; echo OK",
            10,
            "",
        )],
    );
    let modified = project.run(&["start", "modified.toml"]);
    assert_eq!(
        modified.data["rows"][0]["summary"]["code"],
        "protected_path_changed"
    );
}

#[test]
fn refuses_to_store_campaign_state_under_a_protected_path() {
    let project = Project::new();
    let cwd = project.cwd.parent().unwrap();
    spec(
        cwd,
        "checks",
        "protect = ['state']\n",
        &[row("one", "echo OK", 10, "")],
    );
    let error = project
        .try_run_from(&["start", "checks.toml"], cwd)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("protected path overlaps adapter state"),
        "{error}"
    );
    assert!(!project.state.join("runs").exists());
}

#[test]
fn unreadable_protected_directory_fails_the_row() {
    use std::os::unix::fs::PermissionsExt;

    let project = Project::new();
    let evidence = project.cwd.join("evidence");
    fs::create_dir(&evidence).unwrap();
    fs::write(evidence.join("saved"), "original").unwrap();
    spec(
        &project.cwd,
        "hidden",
        "protect = ['evidence']\n",
        &[row("one", "chmod 000 evidence; echo OK", 10, "")],
    );
    let result = project.run(&["start", "hidden.toml"]);
    // Restore permissions before assertions so tempdir cleanup always succeeds.
    fs::set_permissions(&evidence, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result.data["status"], "failed", "{}", result.text);
    assert_eq!(
        result.data["rows"][0]["summary"]["code"],
        "protected_path_changed",
        "{}",
        result.text
    );
    assert!(result.data["rows"][0]["summary"]["text"]
        .as_str()
        .unwrap()
        .contains("evidence/saved"));
}
