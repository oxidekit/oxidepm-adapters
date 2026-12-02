use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::record::Store;
use oxidepm_adapter_runs::verbs::{execute, Reply};
use oxidepm_runtime_testkit::{hex, wait_for};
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

    fn spec(&self, name: &str, settings: &str, rows: &str) {
        fs::write(
            self.cwd.join(format!("{name}.toml")),
            format!("name = '{name}'\n{settings}{rows}"),
        )
        .unwrap();
    }

    fn invoke(&self, argv: &[&str], dry_run: bool) -> io::Result<Reply> {
        execute(
            &self.state,
            &call("runs-campaign", &self.cwd, argv, dry_run),
        )
    }

    fn start(&self, name: &str) -> Reply {
        self.invoke(&["start", &format!("{name}.toml")], false)
            .unwrap()
    }

    fn state(&self, name: &str) -> Value {
        serde_json::from_slice(
            &fs::read(self.state.join(format!("runs/campaigns/{name}/state.json"))).unwrap(),
        )
        .unwrap()
    }
}

fn call(verb: &str, cwd: &Path, argv: &[&str], dry_run: bool) -> InvokeParams {
    InvokeParams {
        verb: verb.into(),
        cwd: cwd.to_str().unwrap().into(),
        argv: argv.iter().map(|arg| (*arg).into()).collect(),
        dry_run,
        actor: ActorView {
            class: "cli".into(),
            label: "fixture".into(),
        },
        tty: false,
    }
}

fn row(id: &str, script: &str, timeout_secs: u64, settings: &str) -> String {
    let argv = serde_json::to_string(&["sh", "-c", script]).unwrap();
    format!("\n[[rows]]\nid = '{id}'\nargv = {argv}\ntimeout_secs = {timeout_secs}\npass_line = '^OK$'\n{settings}\n")
}

fn statuses(value: &Value) -> Vec<&str> {
    value["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["status"].as_str().unwrap())
        .collect()
}

#[test]
fn runs_rows_in_order_and_writes_a_checksummed_summary() {
    let project = Project::new();
    let rows = ["first", "second", "third"]
        .map(|id| {
            row(
                id,
                &format!("echo {id} >> order; echo OK"),
                10,
                "area = 'core'",
            )
        })
        .concat();
    project.spec("checks", "areas = ['core', 'docs']\n", &rows);
    let reply = project.start("checks");
    assert_eq!(reply.exit_code, 0, "{}", reply.text);
    assert_eq!(
        fs::read_to_string(project.cwd.join("order")).unwrap(),
        "first\nsecond\nthird\n"
    );
    let state = project.state("checks");
    assert_eq!(state["schema"], 1);
    assert_eq!(state["status"], "passed");
    assert_eq!(statuses(&state), ["passed", "passed", "passed"]);
    let store = Store::open(&project.state).unwrap();
    assert_eq!(store.verify().unwrap(), 12);
    assert!(store
        .records()
        .unwrap()
        .iter()
        .all(|r| r.run.verb == "campaign-row" && r.run.campaign == "checks"));

    let status = project.invoke(&["status", "checks"], false).unwrap();
    assert!(status.text.contains("first passed"));
    assert_eq!(statuses(&status.data), ["passed", "passed", "passed"]);
    let path = reply.data["summary"].as_str().unwrap();
    let summary_bytes = fs::read(project.state.join(path)).unwrap();
    let checksum = hex(&summary_bytes);
    assert_eq!(reply.data["summary_sha256"], checksum);
    assert!(reply.text.contains(&checksum));
    let summary: Value = serde_json::from_slice(&summary_bytes).unwrap();
    assert_eq!(summary["verdict"], "PARTIAL PASS");
    assert_eq!(summary["areas_covered"], serde_json::json!(["core"]));
    for (id, row) in ["first", "second", "third"]
        .iter()
        .zip(summary["rows"].as_array().unwrap())
    {
        assert_eq!(row["id"], *id);
        assert_eq!(row["verdict"], "PASS");
        let bytes = fs::read(project.state.join(row["log"].as_str().unwrap())).unwrap();
        assert_eq!(row["log_sha256"], hex(&bytes));
    }
    let repeated = project.invoke(&["step", "checks"], false).unwrap();
    assert_eq!(repeated.data["summary_sha256"], checksum);
    assert_eq!(store.verify().unwrap(), 12);
}

#[test]
fn a_forbidden_line_stops_the_campaign_and_skips_later_rows() {
    let project = Project::new();
    let rows = [
        row("first", "echo OK", 10, ""),
        row("second", "echo ERROR; echo OK", 10, "forbid = ['^ERROR$']"),
        row("third", "touch skipped; echo OK", 10, ""),
    ]
    .concat();
    project.spec("checks", "", &rows);
    let reply = project.start("checks");
    assert_eq!(reply.exit_code, 1);
    let state = project.state("checks");
    assert_eq!(state["status"], "failed");
    assert_eq!(statuses(&state), ["passed", "failed", "skipped"]);
    assert_eq!(state["rows"][1]["summary"]["code"], "forbidden_line");
    assert!(!project.cwd.join("skipped").exists());
}

#[test]
fn steps_pause_for_the_next_timeout_and_use_the_saved_spec() {
    let project = Project::new();
    let rows = [
        row("first", "echo first >> order; echo OK", 2, ""),
        row("second", "echo second >> order; echo OK", 10, ""),
    ]
    .concat();
    project.spec("checks", "", &rows);
    let first = project
        .invoke(&["start", "checks.toml", "--budget", "4"], false)
        .unwrap();
    assert_eq!(first.exit_code, 0, "{}", first.text);
    assert_eq!(first.data["status"], "paused");
    assert_eq!(statuses(&project.state("checks")), ["passed", "pending"]);
    fs::remove_file(project.cwd.join("checks.toml")).unwrap();
    let second = project
        .invoke(&["step", "checks", "--budget", "10"], false)
        .unwrap();
    assert_eq!(second.exit_code, 0, "{}", second.text);
    assert_eq!(second.data["status"], "passed");
    assert_eq!(
        fs::read_to_string(project.cwd.join("order")).unwrap(),
        "first\nsecond\n"
    );
}

#[test]
fn validates_every_program_on_dry_run_without_creating_state() {
    let project = Project::new();
    let good = row("first", "touch ran; echo OK", 2, "");
    project.spec("ok", "", &good);
    let plan = project.invoke(&["start", "ok.toml"], true).unwrap();
    assert_eq!(plan.data["dry_run"], true);
    assert_eq!(plan.data["rows"][0]["id"], "first");

    let bad = row("second", "echo OK", 2, "").replace("\"sh\"", "\"./missing\"");
    project.spec("invalid", "", &(good + &bad));
    let error = project
        .invoke(&["start", "invalid.toml"], true)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("row second"), "{error}");
    assert!(!project.cwd.join("ran").exists());
    assert!(!project.state.join("runs").exists());
}

#[test]
fn a_live_step_saves_the_group_and_refuses_an_overlapping_step() {
    let project = Project::new();
    project.spec(
        "checks",
        "",
        &row(
            "one",
            "echo $$ > pid; while [ ! -e release ]; do sleep 0.02; done; echo OK",
            15,
            "",
        ),
    );
    let paused = project
        .invoke(&["start", "checks.toml", "--budget", "1"], false)
        .unwrap();
    assert_eq!(paused.data["status"], "paused");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| project.invoke(&["step", "checks"], false));
        let running = wait_for(8, || {
            project.state("checks")["rows"][0]["pgid_start_ticks"]
                .as_u64()
                .is_some()
                && project.cwd.join("pid").exists()
        });
        let second = running.then(|| project.invoke(&["step", "checks"], false));
        let state = project.state("checks");
        let unrelated = running.then(|| {
            execute(
                &project.state,
                &call("runs", &project.cwd, &["noop", "other"], false),
            )
        });
        fs::write(project.cwd.join("release"), "").unwrap();
        let first = first.join().unwrap().unwrap();
        assert!(running, "row was not recorded as running");
        assert_eq!(first.data["status"], "passed", "{}", first.text);
        let refusal = second.unwrap().expect_err("overlapping step was accepted");
        assert_eq!(refusal.kind(), io::ErrorKind::WouldBlock);
        let row = &state["rows"][0];
        assert_eq!(row["status"], "running");
        assert!(row["started_ms"].as_u64().is_some());
        let pid: u64 = fs::read_to_string(project.cwd.join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(row["pgid"], pid);
        assert!(row["pgid_start_ticks"].as_u64().unwrap() > 0);
        assert_eq!(unrelated.unwrap().unwrap().exit_code, 0);
        assert_eq!(Store::open(&project.state).unwrap().verify().unwrap(), 8);
    });
}

#[test]
fn stops_before_the_next_row_when_the_money_cap_is_spent() {
    let project = Project::new();
    let rows = [
        row("first", "echo OK", 10, ""),
        row("second", "touch extra; echo OK", 10, ""),
    ]
    .concat();
    project.spec(
        "checks",
        "[money]\ncap = 2\nunit_cost = 2\nunit_secs = 60\n",
        &rows,
    );
    let reply = project.start("checks");
    assert_eq!(reply.exit_code, 1);
    let state = project.state("checks");
    assert_eq!(state["status"], "capped");
    assert_eq!(state["spent_units"], 2);
    assert_eq!(statuses(&state), ["passed", "capped"]);
    assert!(!project.cwd.join("extra").exists());
}

#[test]
fn refuses_a_step_from_a_different_working_directory() {
    let project = Project::new();
    project.spec("checks", "", &row("one", "echo OK", 10, ""));
    project
        .invoke(&["start", "checks.toml", "--budget", "1"], false)
        .unwrap();
    let other = tempfile::tempdir().unwrap();
    let call = call("runs-campaign", other.path(), &["step", "checks"], false);
    let error = execute(&project.state, &call).unwrap_err();
    assert!(error.to_string().contains("scope differs"), "{error}");
    assert_eq!(statuses(&project.state("checks")), ["pending"]);
}

#[test]
fn ends_the_remaining_processes_in_the_row_session() {
    let project = Project::new();
    let script = "sleep 20 & echo $! > sleeper.pid; echo OK";
    project.spec("checks", "", &row("one", script, 10, ""));
    let reply = project.start("checks");
    assert_eq!(reply.exit_code, 0, "{}", reply.text);
    let pid: u32 = fs::read_to_string(project.cwd.join("sleeper.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let stat = PathBuf::from(format!("/proc/{pid}/stat"));
    assert!(
        wait_for(5, || !stat.exists()),
        "row child {pid} still exists"
    );
}

#[test]
fn keeps_the_remaining_wall_cap_between_steps() {
    let project = Project::new();
    let rows = [
        row("first", "echo OK", 1, ""),
        row("second", "touch extra; echo OK", 10, ""),
    ]
    .concat();
    project.spec("checks", "total_wall_secs = 1\n", &rows);
    let first = project
        .invoke(&["start", "checks.toml", "--budget", "2"], false)
        .unwrap();
    assert_eq!(first.data["status"], "paused");
    let second = project.invoke(&["step", "checks"], false).unwrap();
    assert_eq!(second.data["status"], "capped");
    assert_eq!(second.data["spent_secs"], 1);
    assert_eq!(statuses(&second.data), ["passed", "capped"]);
    assert!(!project.cwd.join("extra").exists());
}
