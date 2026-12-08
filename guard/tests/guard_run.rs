use std::fs::{self, File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};

use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env};
use serde_json::Value;

const WARNING: &str = "guard unavailable, running without a gate";

fn guard_env() -> Env {
    let mut env = Env::bare(&[]);
    fs::write(
        env.adapter_state_dir("guard").join("config.toml"),
        "[gate]\ntick_ms = 50\n[slot_rules.build]\nmin_slots = 1\nmax_slots = 1\n",
    )
    .unwrap();
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

fn wrapper(path: &Path, class: &str) -> Command {
    let mut command = Command::new("bash");
    command
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tools/guard-run"))
        .args(["--project", "work", "--class", class])
        .env_remove("OXIDEPM_ACTOR")
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(path.to_owned())
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap(),
        );
    command
}

fn real_wrapper(env: &Env) -> Command {
    let mut command = wrapper(core_bins().cli.parent().unwrap(), "build");
    command
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .current_dir(env.project());
    command
}

fn records(env: &Env) -> Vec<Value> {
    let path = env.adapter_state_dir("guard").join("jobs.jsonl");
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn run_and_check(command: &mut Command, code: i32) -> std::process::Output {
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    output
}

#[test]
fn passes_through_exit_status_and_releases() {
    let env = guard_env();
    let output = run_and_check(
        real_wrapper(&env).args([
            "--weight",
            "1",
            "--tag",
            "one",
            "--tag",
            "two",
            "--label",
            "job label",
            "--log",
            "/job.log",
            "--",
            "bash",
            "-c",
            "printf '%s' \"$1\"; exit 42",
            "command",
            "a b",
        ]),
        42,
    );
    assert_eq!(output.stdout, b"a b");
    let jobs = records(&env);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["exit_code"], 42);
    assert_eq!(jobs[0]["outcome"], "failed");
    assert_eq!(jobs[0]["tags"], serde_json::json!(["one", "two"]));
    assert_eq!(jobs[0]["label"], "job label");
    assert_eq!(jobs[0]["log_path"], "/job.log");
}

fn signal(child: &Child, signal: i32) {
    let result = unsafe { libc::kill(child.id() as i32, signal) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
}

#[test]
fn forwards_term_and_releases_after_the_child_exits() {
    let env = guard_env();
    let ready = env.project().join("ready");
    let mut child = real_wrapper(&env)
        .args([
            "--",
            "bash",
            "-c",
            r#"trap 'exit 43' TERM; touch "$1"; for ((i=0;i<100;i++)); do sleep .05; done; exit 4"#,
            "command",
        ])
        .arg(&ready)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();

    let started = wait_for(5, || ready.exists());
    if started {
        signal(&child, libc::SIGTERM);
    }
    let status = child.wait().unwrap();
    assert!(started, "{status}");
    assert_eq!(status.code(), Some(43));
    let jobs = records(&env);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["exit_code"], 43);
}

#[test]
fn lease_reclaims_the_slot_after_wrapper_is_killed() {
    let env = guard_env();
    let project = env.project();
    let ready = project.join("ready");
    let done = project.join("done");
    let mut child = real_wrapper(&env)
        .args([
            "--lease",
            "2",
            "--",
            "bash",
            "-c",
            "touch \"$1\"; sleep .5; touch \"$2\"",
            "command",
        ])
        .arg(&ready)
        .arg(&done)
        .spawn()
        .unwrap();
    let started = wait_for(5, || ready.exists());
    if started {
        child.kill().unwrap();
    }
    let status = child.wait().unwrap();
    assert!(started, "{status}");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(wait_for(5, || done.exists()));
    assert!(wait_for(5, || {
        records(&env)
            .first()
            .is_some_and(|job| job["outcome"] == "lease_expired")
    }));
    let acquired = env.cli(&[
        "guard",
        "gate",
        "acquire",
        "--project",
        "next",
        "--class",
        "build",
    ]);
    assert_eq!(acquired.code, 0, "{}", acquired.all());
}

fn stop_guard(env: &Env) {
    let result = env.cli(&["adapter", "disable", "guard"]);
    assert_eq!(result.code, 0, "{}", result.all());
}

#[test]
fn runs_without_a_gate_when_guard_is_stopped() {
    let env = guard_env();
    stop_guard(&env);
    let output = run_and_check(
        real_wrapper(&env).args(["--", "bash", "-c", "echo ran; exit 9"]),
        9,
    );
    assert_eq!(output.stdout, b"ran\n");
    assert!(String::from_utf8_lossy(&output.stderr).contains(WARNING));
}

#[test]
fn no_fail_open_keeps_the_command_from_running() {
    let env = guard_env();
    stop_guard(&env);
    let output = run_and_check(
        real_wrapper(&env).args(["--no-fail-open", "--", "echo", "ran"]),
        75,
    );
    assert!(output.stdout.is_empty());
}

fn executable(dir: &Path, name: &str, script: &str) {
    let path = dir.join(name);
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
}

fn shim_wrapper(dir: &Path) -> Command {
    let mut command = wrapper(dir, "build");
    command
        .env("HOME", dir)
        .env("OXIDEPM_HOME", dir.join("unused"))
        .arg("--state-dir")
        .arg(dir)
        .env("CALLS", dir.join("calls"))
        .env("DELAYS", dir.join("delays"));
    command
}

#[test]
fn retries_rate_limit_refusals_with_fifteen_second_delays() {
    let dir = tempfile::tempdir().unwrap();
    executable(
        dir.path(),
        "oxidepm",
        r#"#!/bin/bash
printf '%s\n' "$*" >> "$CALLS"
case "$3" in
    acquire)
        case $(wc -l < "$CALLS") in
            1) echo 'E_RATE_LIMITED' >&2; exit 1 ;;
            2) echo 'asked too often' >&2; exit 2 ;;
        esac
        printf 'ticket=t-retry state=granted lease_expires=2099-01-01T00:00:00Z\n'
        ;;
    release) exit 0 ;;
    *) exit 99 ;;
esac
"#,
    );
    executable(
        dir.path(),
        "sleep",
        "#!/bin/bash\nprintf '%s\\n' \"$*\" >> \"$DELAYS\"\n",
    );
    let output = run_and_check(shim_wrapper(dir.path()).args(["--", "echo", "ran"]), 0);
    assert_eq!(output.stdout, b"ran\n");
    assert_eq!(
        fs::read_to_string(dir.path().join("delays")).unwrap(),
        "15\n15\n"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        concat!(
            "guard gate acquire --project work --class build\n",
            "guard gate acquire --project work --class build\n",
            "guard gate acquire --project work --class build\n",
            "guard gate release t-retry --exit 0\n"
        )
    );
}

fn queued_shim(dir: &Path) -> PathBuf {
    executable(
        dir,
        "oxidepm",
        r#"#!/bin/bash
printf '%s\n' "$*" >> "$CALLS"
if [[ $3 == acquire ]]; then
    printf 'ticket=t-wait state=queued position=1 reason=waiting_for_slots\n'
    exit 10
fi
"#,
    );
    let path = dir.join("gate.status.txt");
    fs::write(&path, "ticket=t-wait state=queued position=1 pool=build reason=waiting_for_slots lease_expires=-\n").unwrap();
    path
}

#[test]
fn treats_an_old_ticket_file_as_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let path = queued_shim(dir.path());
    fs::write(
        dir.path().join("status.v1.json"),
        r#"{"interval_seconds":1}"#,
    )
    .unwrap();
    File::open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(10))
        .unwrap();

    let output = run_and_check(shim_wrapper(dir.path()).args(["--", "echo", "ran"]), 0);
    assert_eq!(output.stdout, b"ran\n");
    assert!(String::from_utf8_lossy(&output.stderr).contains(WARNING));
    assert!(fs::read_to_string(dir.path().join("calls"))
        .unwrap()
        .ends_with("guard gate release t-wait --exit 0\n"));
}

#[test]
fn waits_for_its_ticket_in_the_file_without_polling_the_verb() {
    let dir = tempfile::tempdir().unwrap();
    queued_shim(dir.path());
    executable(
        dir.path(),
        "sleep",
        r#"#!/bin/bash
printf '%s\n' "$*" >> "$DELAYS"
printf 'ticket=t-wait-longer state=queued position=1 pool=build reason=waiting_for_slots lease_expires=-\nticket=t-wait state=running position=0 pool=build reason=- lease_expires=2099-01-01T00:00:00Z\n' > "${CALLS%/*}/gate.status.txt"
"#,
    );
    let output = run_and_check(shim_wrapper(dir.path()).args(["--", "echo", "ran"]), 0);
    assert_eq!(output.stdout, b"ran\n");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(
        fs::read_to_string(dir.path().join("delays")).unwrap(),
        "2\n"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("calls"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn explicit_refusals_do_not_run_the_command() {
    let env = guard_env();
    let mut command = wrapper(core_bins().cli.parent().unwrap(), "unknown");
    command
        .args(["--", "echo", "ran"])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .current_dir(env.project());
    let output = run_and_check(&mut command, 2);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("E_GUARD_GATE_POOL"));
}

#[test]
fn forwards_interrupt_and_passes_through_the_child_status() {
    let env = guard_env();
    let ready = env.project().join("ready");
    // The child waits with shell builtins only, because bash can drop a trapped SIGINT that
    // arrives while it starts or reaps another program. Each short read lets a pending trap run.
    // The loop is bounded at a minute, so a signal that never arrives still ends in status 4.
    let mut child = real_wrapper(&env)
        .args([
            "--",
            "bash",
            "-c",
            r#"trap 'exit 44' INT; : > "$1"; for ((i=0;i<1200;i++)); do read -r -t .05; done; exit 4"#,
            "command",
        ])
        .arg(&ready)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep the pipe open: `Child::wait` would close it and end the reads at once.
    let _stdin = child.stdin.take();

    let started = wait_for(30, || ready.exists());
    if started {
        signal(&child, libc::SIGINT);
    }
    let status = child.wait().unwrap();
    assert!(started, "{status}");
    assert_eq!(status.code(), Some(44));
    assert_eq!(records(&env)[0]["exit_code"], 44);
}

#[test]
fn treats_cli_flags_in_labels_as_literal_text() {
    let env = guard_env();
    run_and_check(
        real_wrapper(&env).args(["--label", "--dry-run", "--", "true"]),
        0,
    );
    let jobs = records(&env);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["label"], "--dry-run");
}

#[test]
fn stops_retrying_a_persistent_rate_limit() {
    let dir = tempfile::tempdir().unwrap();
    executable(
        dir.path(),
        "oxidepm",
        "#!/bin/bash\nprintf '%s\\n' \"$*\" >> \"$CALLS\"\necho E_RATE_LIMITED >&2\nexit 1\n",
    );
    executable(
        dir.path(),
        "sleep",
        "#!/bin/bash\nprintf '%s\\n' \"$*\" >> \"$DELAYS\"\n",
    );
    let output = run_and_check(
        shim_wrapper(dir.path()).args(["--no-fail-open", "--", "echo", "ran"]),
        75,
    );
    assert!(output.stdout.is_empty());
    assert_eq!(
        fs::read_to_string(dir.path().join("delays")).unwrap(),
        "15\n".repeat(20)
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("calls"))
            .unwrap()
            .lines()
            .count(),
        21
    );
}

#[test]
fn releases_a_waiter_when_its_maximum_wait_elapses() {
    let env = guard_env();
    let holder = env.cli(&[
        "guard",
        "gate",
        "acquire",
        "--project",
        "other",
        "--class",
        "build",
    ]);
    assert_eq!(holder.code, 0, "{}", holder.all());
    let output = run_and_check(
        real_wrapper(&env).args(["--max-wait", "1", "--no-fail-open", "--", "echo", "ran"]),
        75,
    );
    assert!(output.stdout.is_empty(), "{output:?}");
    let jobs = records(&env);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["outcome"], "cancelled");
}
