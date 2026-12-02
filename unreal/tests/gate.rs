//! The local Unreal gate through the real daemon, with temporary engine views.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;

use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env};
use serde_json::Value;

fn setup() -> Env {
    static ADAPTER: OnceLock<Adapter> = OnceLock::new();
    let env = Env::new(ADAPTER.get_or_init(|| {
        Adapter::new(
            env!("CARGO_MANIFEST_DIR"),
            env!("CARGO_BIN_EXE_oxidepm-unreal"),
        )
    }));
    fs::write(env.project().join("Sample.uproject"), "{}").unwrap();
    env
}

fn engine(project: &Path, name: &str) -> PathBuf {
    let engine = project.join(name);
    let program = engine.join("Engine/Build/BatchFiles/Linux/Build.sh");
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    fs::write(
        &program,
        format!(
            "#!/bin/sh\n\
             echo \"FIXTURE_START $(date +%s%N)\"\n\
             delay=0\n\
             if [ \"$1\" = First ]; then delay=2; fi\n\
             FAKE_DELAY_SECONDS=$delay {} \"$@\"\n\
             status=$?\n\
             if [ \"$1\" = First ]; then\n\
                until [ -f release ]; do sleep 0.05; done\n\
             fi\n\
             echo \"FIXTURE_END $(date +%s%N)\"\n\
             exit \"$status\"\n",
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/fake-ubt")
                .display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
    engine
}

struct Invocation {
    child: Child,
    stdout: tempfile::NamedTempFile,
    stderr: tempfile::NamedTempFile,
}

impl Invocation {
    fn start(env: &Env, args: &[&str]) -> Self {
        let stdout = tempfile::NamedTempFile::new().unwrap();
        let stderr = tempfile::NamedTempFile::new().unwrap();
        let child = Command::new(&core_bins().cli)
            .env("HOME", &env.home)
            .env("OXIDEPM_HOME", &env.home)
            .current_dir(env.project())
            .args(args)
            .stdin(Stdio::null())
            .stdout(stdout.reopen().unwrap())
            .stderr(stderr.reopen().unwrap())
            .spawn()
            .unwrap();
        Self {
            child,
            stdout,
            stderr,
        }
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.stderr.path()).unwrap()
    }

    fn finish(&mut self) -> (Option<i32>, String, String) {
        assert!(
            wait_for(20, || self.child.try_wait().unwrap().is_some()),
            "{}",
            self.stderr()
        );
        (
            self.child.wait().unwrap().code(),
            fs::read_to_string(self.stdout.path()).unwrap(),
            self.stderr(),
        )
    }
}

impl Drop for Invocation {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ubt<'a>(engine: &'a Path, target: &'a str) -> [&'a str; 8] {
    [
        "unreal",
        "ubt",
        "--engine",
        engine.to_str().unwrap(),
        "--project",
        "Sample.uproject",
        "--target",
        target,
    ]
}

fn timestamp(logs: &Path, marker: &str) -> Option<u64> {
    fs::read_dir(logs).ok()?.flatten().find_map(|file| {
        fs::read_to_string(file.path())
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix(marker)?.parse().ok())
    })
}

fn two_jobs(same_engine: bool, slots: &str, waiting_for: Option<&str>) -> (u64, u64) {
    let env = setup();
    let first_engine = engine(&env.project(), "engine-a");
    let second_engine = if same_engine {
        first_engine.clone()
    } else {
        engine(&env.project(), "engine-b")
    };
    let first_logs = env.project().join("first/logs");
    let second_logs = env.project().join("second/logs");
    let first_args = [
        &ubt(&first_engine, "First")[..],
        &["--work", "first", "--slots", slots, "--timeout", "15"],
    ]
    .concat();
    let second_args = [
        &ubt(&second_engine, "Second")[..],
        &["--work", "second", "--slots", slots, "--wait", "8"],
    ]
    .concat();
    let mut first = Invocation::start(&env, &first_args);
    assert!(
        wait_for(10, || timestamp(&first_logs, "FIXTURE_START ").is_some()),
        "{}",
        first.stderr()
    );
    let mut second = Invocation::start(&env, &second_args);
    if let Some(reason) = waiting_for {
        assert!(
            wait_for(5, || second.stderr().contains(reason)),
            "{}",
            second.stderr()
        );
        assert!(timestamp(&second_logs, "FIXTURE_START ").is_none());
    } else {
        assert!(
            wait_for(5, || timestamp(&second_logs, "FIXTURE_END ").is_some()),
            "{}",
            second.stderr()
        );
        assert!(timestamp(&first_logs, "FIXTURE_END ").is_none());
    }
    fs::write(env.project().join("release"), "").unwrap();
    for job in [&mut first, &mut second] {
        let (code, stdout, stderr) = job.finish();
        assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    }
    (
        timestamp(&first_logs, "FIXTURE_END ").unwrap(),
        timestamp(&second_logs, "FIXTURE_START ").unwrap(),
    )
}

#[test]
fn two_jobs_for_one_engine_run_in_order() {
    let (first_end, second_start) = two_jobs(true, "2", Some("waiting: engine busy"));
    assert!(first_end <= second_start);
}

#[test]
fn two_engine_views_can_run_at_the_same_time() {
    let (first_end, second_start) = two_jobs(false, "2", None);
    assert!(second_start < first_end);
}

#[test]
fn two_engine_views_share_a_single_heavy_slot() {
    let (first_end, second_start) = two_jobs(false, "1", Some("waiting: heavy slot busy"));
    assert!(first_end <= second_start);
}

#[test]
fn a_killed_adapter_releases_its_locks() {
    let env = setup();
    let engine = engine(&env.project(), "engine");
    let mut first = Invocation::start(
        &env,
        &[
            &ubt(&engine, "Report")[..],
            &["--min-mem-gib", "1000000000"],
        ]
        .concat(),
    );
    assert!(
        wait_for(10, || first.stderr().contains("waiting: available memory")),
        "{}",
        first.stderr()
    );
    let pids = env.adapter_pids();
    let [pid] = pids.as_slice() else {
        panic!("expected one running adapter, got {pids:?}");
    };
    // SAFETY: this is the adapter process started by this test's daemon for the waiting call.
    assert_eq!(unsafe { libc::kill(*pid, libc::SIGKILL) }, 0);
    assert_ne!(first.finish().0, Some(0));

    let second = env.cli(&[&ubt(&engine, "Report")[..], &["--wait", "1"]].concat());
    assert_eq!(second.code, 0, "{}", second.all());
    assert!(!second.stderr.contains("waiting:"), "{}", second.all());
}

#[test]
fn dry_runs_and_games_leave_the_lock_directory_absent() {
    let env = setup();
    let engine = engine(&env.project(), "engine");
    let state = env.adapter_state_dir("unreal");
    let locks = state.join("unreal/locks");
    let dry = env.cli(
        &[
            &["--dry-run"][..],
            &ubt(&engine, "Report")[..],
            &["--slots", "2", "--max-load", "30", "--wait", "3"],
        ]
        .concat(),
    );
    assert_eq!(dry.code, 0, "{}", dry.all());
    assert!(
        dry.stdout.contains(locks.to_str().unwrap()),
        "{}",
        dry.all()
    );
    assert!(dry.stdout.contains("would lock engine:"), "{}", dry.all());
    assert!(dry.stdout.contains("heavy-0.lock"), "{}", dry.all());
    assert!(dry.stdout.contains("heavy-1.lock"), "{}", dry.all());
    assert!(dry.stdout.contains("load 30"), "{}", dry.all());
    assert!(!locks.exists());
    assert!(!env.project().join(".oxidepm").exists());

    let game = engine.join("Engine/Build/BatchFiles/Linux/Build.sh");
    let run = env.cli(&[
        "--json",
        "unreal",
        "game",
        "--exe",
        game.to_str().unwrap(),
        "--min-mem-gib",
        "1000000000",
        "--wait",
        "1",
    ]);
    assert_eq!(run.code, 0, "{}", run.all());
    let result: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(result["result"]["ok"], true);
    assert_eq!(result["result"]["waits"], serde_json::json!([]));
    assert!(!locks.exists());
}

#[test]
fn a_resource_wait_ends_at_the_wait_limit() {
    let env = setup();
    let engine = engine(&env.project(), "engine");
    let run = env.cli(
        &[
            &["--json"][..],
            &ubt(&engine, "Report")[..],
            &["--min-mem-gib", "1000000000", "--wait", "1"],
        ]
        .concat(),
    );
    assert_eq!(run.code, 1, "{}", run.all());
    let value: Value = serde_json::from_str(&run.stdout).unwrap();
    let result = &value["result"];
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["fail_kind"], "wait", "{result}");
    assert_eq!(result["error"], "waited 1 s: available memory", "{result}");
    assert_eq!(result["waits"][0]["reason"], "available memory", "{result}");
    assert_eq!(result["attempts"], serde_json::json!([]));
    assert!(!env.project().join(".oxidepm").exists());
}

#[test]
fn the_gate_options_report_invalid_values() {
    let env = setup();
    let engine = engine(&env.project(), "engine");
    for (option, value, expected) in [
        ("--slots", "5", "must be an integer from 1 to 4"),
        ("--wait", "3301", "must be an integer from 1 to 3300"),
        ("--retries", "11", "must be an integer from 0 to 10"),
        ("--max-load", "NaN", "must be a finite non-negative number"),
        (
            "--min-mem-gib",
            "-1",
            "must be a finite non-negative number",
        ),
        (
            "--min-swap-gib",
            "inf",
            "must be a finite non-negative number",
        ),
    ] {
        let run = env.cli(&[&ubt(&engine, "Report")[..], &[option, value]].concat());
        assert_eq!(run.code, 2, "{}", run.all());
        assert!(
            run.stderr.contains(&format!("{option} {expected}")),
            "{}",
            run.all()
        );
    }
    assert!(!env
        .adapter_state_dir("unreal")
        .join("unreal/locks")
        .exists());
}

#[test]
fn the_wait_limit_reports_a_busy_engine() {
    let env = setup();
    let engine = engine(&env.project(), "engine");
    let logs = env.project().join("first/logs");
    let mut first = Invocation::start(
        &env,
        &[
            &ubt(&engine, "First")[..],
            &["--slots", "2", "--work", "first", "--timeout", "15"],
        ]
        .concat(),
    );
    assert!(
        wait_for(10, || timestamp(&logs, "FIXTURE_START ").is_some()),
        "{}",
        first.stderr()
    );
    let second = env.cli(
        &[
            &["--json"][..],
            &ubt(&engine, "Second")[..],
            &["--slots", "2", "--wait", "1"],
        ]
        .concat(),
    );
    fs::write(env.project().join("release"), "").unwrap();
    assert_eq!(first.finish().0, Some(0));
    assert_eq!(second.code, 1, "{}", second.all());
    let result: Value = serde_json::from_str(&second.stdout).unwrap();
    let result = &result["result"];
    assert_eq!(result["fail_kind"], "wait", "{result}");
    assert_eq!(result["error"], "waited 1 s: engine busy", "{result}");
    assert_eq!(result["waits"].as_array().unwrap().len(), 1);
    let wait = &result["waits"][0];
    assert_eq!(wait["reason"], "engine busy");
    assert!((wait["secs"].as_f64().unwrap() - 1.0).abs() < 0.001);
    assert!(!env.project().join(".oxidepm").exists());
}
