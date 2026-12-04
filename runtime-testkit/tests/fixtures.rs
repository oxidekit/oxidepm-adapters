use std::fs;
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::poll::{poll, PollFd, PollFlags};
use nix::sys::signal::Signal;
use nix::sys::wait::{waitpid, WaitStatus};
use nix::unistd::Pid;
use oxidepm_runtime_testkit::fixtures::{
    run_hang_and_kill, runs_fixture, unreal_fixture, unreal_samples_dir,
    wait_for_hang_ready_and_kill, FakeHost, CONFLICTING_INSTANCE_EXIT_CODE,
    CONFLICTING_INSTANCE_PREFIX,
};
use oxidepm_runtime_testkit::wait_for;

struct FixtureCase {
    name: &'static str,
    path: std::path::PathBuf,
    default_marker: &'static str,
}

fn all_fixtures() -> Vec<FixtureCase> {
    vec![
        FixtureCase {
            name: "fake-ubt",
            path: unreal_fixture("fake-ubt"),
            default_marker: "Result: Succeeded",
        },
        FixtureCase {
            name: "fake-uat",
            path: unreal_fixture("fake-uat"),
            default_marker: "BUILD SUCCESSFUL",
        },
        FixtureCase {
            name: "fake-editor-cmd",
            path: unreal_fixture("fake-editor-cmd"),
            default_marker: "FIXTURE_MARKER: PASS",
        },
        FixtureCase {
            name: "fake-packaged-game",
            path: unreal_fixture("fake-packaged-game"),
            default_marker: "FIXTURE_MARKER: PASS",
        },
        FixtureCase {
            name: "fake-ssh",
            path: runs_fixture("fake-ssh"),
            default_marker: "REMOTE_OK",
        },
        FixtureCase {
            name: "fake-rsync",
            path: runs_fixture("fake-rsync"),
            default_marker: "RSYNC_OK",
        },
    ]
}

fn run_fixture(path: &Path, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(path);
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", path.display()))
}

#[test]
fn every_fixture_supports_success_nonzero_conflict_hang_and_missing_marker() {
    let custom_hash = "50040620fdce9c2d1f006fcd84378adee89929f8";

    for fixture in all_fixtures() {
        // 1. success
        let out = run_fixture(&fixture.path, &[], &[("FAKE_MODE", "success")]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{} success failed: stdout={stdout} stderr={stderr}",
            fixture.name
        );
        assert!(
            stdout.contains(fixture.default_marker),
            "{} success missing marker {:?}: {stdout}",
            fixture.name,
            fixture.default_marker
        );

        // 2. nonzero
        let out = run_fixture(
            &fixture.path,
            &[],
            &[("FAKE_MODE", "nonzero"), ("FAKE_EXIT_CODE", "7")],
        );
        assert_eq!(
            out.status.code(),
            Some(7),
            "{} nonzero exit mismatch",
            fixture.name
        );

        // 3. ConflictingInstance (exit 10 + exact message format)
        let out = run_fixture(
            &fixture.path,
            &[],
            &[("FAKE_MODE", "conflict"), ("FAKE_MUTEX_HASH", custom_hash)],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            out.status.code(),
            Some(CONFLICTING_INSTANCE_EXIT_CODE),
            "{} conflict must exit 10: {stdout}",
            fixture.name
        );
        let expected_msg =
            format!("{CONFLICTING_INSTANCE_PREFIX}{custom_hash} is already running.");
        assert!(
            stdout.contains(&expected_msg),
            "{} conflict missing expected message {:?}: {stdout}",
            fixture.name,
            expected_msg
        );

        // 4. missing-marker (exit 0 without pass marker)
        let out = run_fixture(&fixture.path, &[], &[("FAKE_MODE", "missing-marker")]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{} missing-marker must exit 0: {stdout}",
            fixture.name
        );
        assert!(
            !stdout.contains(fixture.default_marker),
            "{} missing-marker unexpectedly printed {:?}: {stdout}",
            fixture.name,
            fixture.default_marker
        );

        // 5. hang (blocks until killed by the test)
        let mut cmd = Command::new(&fixture.path);
        cmd.env("FAKE_MODE", "hang").env("FAKE_HANG_SECONDS", "30");
        let status = run_hang_and_kill(cmd, Duration::from_secs(5));
        assert!(
            !status.success(),
            "{} hang should terminate non-zero after kill: {status:?}",
            fixture.name
        );
    }
}

struct ReapChild(Child);

impl Drop for ReapChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

#[test]
fn readiness_timeout_is_bounded_with_inherited_stdout() {
    const WORKER_DIR: &str = "OXIDEPM_FIXTURE_TIMEOUT_WORKER_DIR";
    if let Some(dir) = std::env::var_os(WORKER_DIR) {
        check_timeout_in_worker(Path::new(&dir));
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("worker.log");
    let log = fs::File::create(&log_path).unwrap();
    let mut worker = ReapChild(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "readiness_timeout_is_bounded_with_inherited_stdout",
                "--nocapture",
            ])
            .env(WORKER_DIR, dir.path())
            .stdin(Stdio::piped())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let release = worker.0.stdin.take().unwrap();
    let returned = wait_for(10, || dir.path().join("returned").is_file());
    // Release the descendant even if the readiness helper is still blocked.
    drop(release);
    let mut status = None;
    let exited = wait_for(10, || {
        status = worker.0.try_wait().unwrap();
        status.is_some()
    });
    let log = fs::read_to_string(log_path).unwrap();
    assert!(exited, "worker did not exit after stdin closed:\n{log}");
    assert!(
        returned,
        "readiness wait stayed blocked while a descendant held stdout:\n{log}"
    );
    assert!(status.unwrap().success(), "{log}");
}

fn check_timeout_in_worker(dir: &Path) {
    // Adopt the fixture's descendant so this worker can reap it after the fixture dies.
    nix::sys::prctl::set_child_subreaper(true).unwrap();
    let pid_path = dir.join("descendant");
    let mut fixture = ReapChild(
        Command::new("/bin/sh")
            .args([
                "-c",
                "exec 3<&0; cat <&3 & printf '%s\\n' \"$!\" > \"$1\"; wait",
                "fixture",
            ])
            .arg(&pid_path)
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut descendant = None;
    assert!(
        wait_for(5, || {
            descendant = fs::read_to_string(&pid_path)
                .ok()
                .and_then(|pid| pid.trim().parse::<i32>().ok());
            descendant.is_some()
        }),
        "fixture did not start the descendant"
    );

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        wait_for_hang_ready_and_kill(&mut fixture.0, Duration::from_millis(100))
    }));
    let reaped = fixture.0.try_wait().unwrap().is_some();
    drop(fixture);
    fs::write(dir.join("returned"), b"").unwrap();
    let descendant = Pid::from_raw(descendant.unwrap());
    assert_eq!(
        waitpid(descendant, None).unwrap(),
        WaitStatus::Exited(descendant, 0)
    );

    assert!(
        reaped,
        "the fixture child was still running after the timeout"
    );
    let panic = outcome.expect_err("fixture was reported ready without writing a marker");
    let message = panic.downcast_ref::<String>().unwrap();
    assert!(
        message.contains("timed out waiting for FAKE_HANG_READY"),
        "{message}"
    );
}

#[test]
fn readiness_accepts_a_marker_split_across_reads() {
    let mut fixture = ReapChild(
        Command::new("/bin/sh")
            .args([
                "-c",
                "printf FAKE_; read -r release || exit 1; printf 'HANG_READY \\r\\n'; read -r hold",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = fixture
        .0
        .stdout
        .as_ref()
        .unwrap()
        .as_fd()
        .try_clone_to_owned()
        .unwrap();
    let readable =
        || poll(&mut [PollFd::new(stdout.as_fd(), PollFlags::POLLIN)], 0u8).unwrap() != 0;
    assert!(
        wait_for(5, &readable),
        "the fixture did not write the first marker fragment"
    );
    let mut stdin = fixture.0.stdin.take().unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            assert!(
                wait_for(5, || !readable()),
                "the first fragment was not read"
            );
            stdin.write_all(b"continue\n").unwrap();
        });
        let status = wait_for_hang_ready_and_kill(&mut fixture.0, Duration::from_secs(10));
        assert!(!status.success());
    });
}

#[test]
#[should_panic(expected = "stdout ended without the FAKE_HANG_READY marker")]
fn readiness_reports_a_missing_marker() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "printf 'fixture output\\n'"]);
    run_hang_and_kill(cmd, Duration::from_secs(5));
}

#[test]
#[should_panic(expected = "early EOF while waiting for FAKE_HANG_READY")]
fn readiness_reports_early_eof_in_a_partial_line() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "printf FAKE_HANG_"]);
    run_hang_and_kill(cmd, Duration::from_secs(5));
}

#[test]
fn cleanup_reaps_a_fixture_that_ignores_sigterm() {
    let mut fixture = ReapChild(
        Command::new("/bin/bash")
            .args([
                "-c",
                "trap '' TERM; printf 'FAKE_HANG_READY\\n'; read -r -t 10 hold",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let _stdin = fixture.0.stdin.take().unwrap();
    let status = wait_for_hang_ready_and_kill(&mut fixture.0, Duration::from_secs(5));
    assert_eq!(status.signal(), Some(Signal::SIGKILL as i32));
    assert_eq!(fixture.0.try_wait().unwrap(), Some(status));
}

#[test]
fn unreal_fixtures_support_abslog_args_log_delay_and_archive_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let log_file = tmp.path().join("logs/uat.log");
    let args_log = tmp.path().join("args.log");
    let archive_dir = tmp.path().join("archive");

    let abslog_arg = format!("-abslog={}", log_file.display());
    let archive_arg = format!("-archivedirectory={}", archive_dir.display());

    let start = Instant::now();
    let out = run_fixture(
        &unreal_fixture("fake-uat"),
        &[&abslog_arg, &archive_arg, "-NoEngineChanges"],
        &[
            ("FAKE_MODE", "success"),
            ("FAKE_DELAY_SECONDS", "0.05"),
            ("FAKE_ARGS_LOG", args_log.to_str().unwrap()),
            ("FAKE_PROJECT", "DemoProject"),
        ],
    );
    let elapsed = start.elapsed();
    assert_eq!(out.status.code(), Some(0));
    assert!(
        elapsed >= Duration::from_millis(40),
        "slow mode finished too quickly: {elapsed:?}"
    );

    let mirrored = fs::read_to_string(&log_file).unwrap();
    assert!(mirrored.contains("BUILD SUCCESSFUL"), "{mirrored}");
    assert!(mirrored.contains("DemoProject"), "{mirrored}");

    let recorded_args = fs::read_to_string(&args_log).unwrap();
    assert!(
        recorded_args.contains("-NoEngineChanges"),
        "{recorded_args}"
    );

    let pak = archive_dir.join("Linux/DemoProject/Content/Paks/DemoProject-Linux.pak");
    assert!(pak.is_file(), "expected fake pak at {}", pak.display());
}

#[test]
fn fake_host_runs_ssh_and_rsync_against_local_target_directory() {
    let host = FakeHost::new();
    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("hello.txt"), "payload-v1\n").unwrap();

    // Sync files to the fake host using `rsync` from FakeHost's PATH.
    let mut rsync = Command::new(host.bin_dir.join("rsync"));
    host.configure_command(&mut rsync);
    let src_arg = format!("{}/", src.path().display());
    let out = rsync
        .args(["-az", &src_arg, "test-host:/srv/app/"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "rsync failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(host.root.join("srv/app/hello.txt")).unwrap(),
        "payload-v1\n"
    );

    // Run a remote command through `ssh` inside the fake host root.
    let mut ssh = Command::new(host.bin_dir.join("ssh"));
    host.configure_command(&mut ssh);
    let out = ssh
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "--",
            "test-host",
            "cat srv/app/hello.txt",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "ssh failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "payload-v1\n");

    assert_eq!(host.rsync_calls().len(), 1);
    assert_eq!(host.ssh_calls().len(), 1);
    assert!(host.ssh_calls()[0].contains("test-host"));

    // Verify path traversal is rejected by fake-rsync.
    let mut bad_rsync = Command::new(host.bin_dir.join("rsync"));
    host.configure_command(&mut bad_rsync);
    let out = bad_rsync
        .args(["-a", &src_arg, "test-host:/srv/../escape/"])
        .output()
        .unwrap();
    assert_ne!(out.status.code(), Some(0));
}

#[test]
fn scrubbed_unreal_log_samples_exist_and_contain_no_private_paths() {
    let dir = unreal_samples_dir();
    let mut count = 0;
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("log") {
            continue;
        }
        count += 1;
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.is_empty(), "{} is empty", path.display());
        for forbidden in ["/home/", "/Users/", "/mnt/", "/root/", "C:\\Users\\"] {
            assert!(
                !text.contains(forbidden),
                "{} contains host-specific path prefix {forbidden:?}",
                path.display()
            );
        }
    }
    assert!(
        count >= 8,
        "expected at least 8 scrubbed log samples, found {count}"
    );
}
