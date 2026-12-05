//! Helpers for locating and driving the shell test fixtures under
//! `runs/tests/fixtures/` and `unreal/tests/fixtures/`.

use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

/// Exit code emitted by UnrealBuildTool when its single-instance mutex is already held.
pub const CONFLICTING_INSTANCE_EXIT_CODE: i32 = 10;

/// Leading substring of UnrealBuildTool's single-instance conflict message.
pub const CONFLICTING_INSTANCE_PREFIX: &str =
    r"A conflicting instance of Global\UnrealBuildTool_Mutex_";

/// Marker emitted by fixtures in `hang` mode right before blocking.
pub const HANG_READY_MARKER: &str = "FAKE_HANG_READY";

/// Workspace root of the adapters repository.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("runtime-testkit lives directly under the workspace root")
        .to_path_buf()
}

/// Directory containing the fake Unreal tool scripts and scrubbed log samples.
pub fn unreal_fixtures_dir() -> PathBuf {
    workspace_root().join("unreal/tests/fixtures")
}

/// Directory containing the scrubbed Unreal log samples.
pub fn unreal_samples_dir() -> PathBuf {
    unreal_fixtures_dir().join("samples")
}

/// Path to one fake Unreal fixture script (for example `"fake-ubt"`).
pub fn unreal_fixture(name: &str) -> PathBuf {
    unreal_fixtures_dir().join(name)
}

/// Directory containing the fake host (`ssh` / `rsync`) scripts.
pub fn runs_fixtures_dir() -> PathBuf {
    workspace_root().join("runs/tests/fixtures")
}

/// Path to one fake runs fixture script (for example `"fake-ssh"`).
pub fn runs_fixture(name: &str) -> PathBuf {
    runs_fixtures_dir().join(name)
}

/// A temporary local directory acting as a fake SSH/rsync target host, plus a
/// `bin/` directory exposing `ssh` and `rsync` stubs that can be prepended to `PATH`.
pub struct FakeHost {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
    pub bin_dir: PathBuf,
    pub ssh_log: PathBuf,
    pub rsync_log: PathBuf,
    real_rsync: bool,
}

impl FakeHost {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("create fake host tempdir");
        let root = dir.path().join("host-root");
        let bin_dir = dir.path().join("bin");
        let ssh_log = dir.path().join("ssh.log");
        let rsync_log = dir.path().join("rsync.log");

        std::fs::create_dir_all(&root).expect("create fake host root");
        std::fs::create_dir_all(&bin_dir).expect("create fake host bin dir");
        symlink(runs_fixture("fake-ssh"), bin_dir.join("ssh")).expect("link fake ssh");
        symlink(runs_fixture("fake-rsync"), bin_dir.join("rsync")).expect("link fake rsync");

        Self {
            _dir: dir,
            root,
            bin_dir,
            ssh_log,
            rsync_log,
            real_rsync: false,
        }
    }

    /// Use real rsync for successful transfers through this host's local fixture.
    pub fn with_real_rsync(mut self) -> Self {
        self.real_rsync = true;
        self
    }

    /// `PATH` value with this fake host's `bin_dir` prepended.
    pub fn path_env(&self) -> String {
        let current = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
        format!("{}:{current}", self.bin_dir.display())
    }

    /// Apply the fake host's `PATH`, `FAKE_HOST_ROOT`, and call-log variables to `cmd`.
    pub fn configure_command<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        if self.real_rsync {
            cmd.env("FAKE_RSYNC_REAL", "1");
        }
        cmd.env("PATH", self.path_env())
            .env("FAKE_HOST_ROOT", &self.root)
            .env("FAKE_SSH_LOG", &self.ssh_log)
            .env("FAKE_RSYNC_LOG", &self.rsync_log)
    }

    /// Recorded `ssh` invocations (one tab-separated line per call).
    pub fn ssh_calls(&self) -> Vec<String> {
        read_lines(&self.ssh_log)
    }

    /// Recorded `rsync` invocations (one tab-separated line per call).
    pub fn rsync_calls(&self) -> Vec<String> {
        read_lines(&self.rsync_log)
    }
}

impl Default for FakeHost {
    fn default() -> Self {
        Self::new()
    }
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(ToOwned::to_owned)
        .collect()
}

/// Spawn a fixture in `hang` mode, wait until it prints `FAKE_HANG_READY`, verify
/// it is still running, terminate only that child process, and reap it.
pub fn run_hang_and_kill(mut cmd: Command, timeout: Duration) -> ExitStatus {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn hanging fixture");
    wait_for_hang_ready_and_kill(&mut child, timeout)
}

/// Wait for `HANG_READY_MARKER` on `child`'s piped stdout, assert the child is
/// still alive, then terminate and reap only `child`. The marker must occupy a
/// whole line after trimming trailing whitespace.
pub fn wait_for_hang_ready_and_kill(child: &mut Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    let readiness = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("expected piped stdout"))
        .and_then(|stdout| read_hang_marker(stdout, deadline));
    let reason = match readiness {
        Ok(MarkerRead::Found) => return terminate_ready_fixture(child),
        Ok(MarkerRead::Missing) => format!("stdout ended without the {HANG_READY_MARKER} marker"),
        Ok(MarkerRead::EarlyEof) => format!("early EOF while waiting for {HANG_READY_MARKER}"),
        Ok(MarkerRead::TimedOut) => {
            format!("timed out waiting for {HANG_READY_MARKER} after {timeout:?}")
        }
        Err(err) => format!("could not read stdout while waiting for {HANG_READY_MARKER}: {err}"),
    };
    kill_and_reap(child);
    panic!("hanging fixture: {reason}");
}

enum MarkerRead {
    Found,
    Missing,
    EarlyEof,
    TimedOut,
}

fn read_hang_marker(mut stdout: ChildStdout, deadline: Instant) -> io::Result<MarkerRead> {
    let mut buffer = [0; 4096];
    let mut line = Vec::new();
    let mut saw_complete_line = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(MarkerRead::TimedOut);
        }
        let timeout =
            PollTimeout::try_from(remaining.as_millis().max(1)).unwrap_or(PollTimeout::MAX);
        match poll(
            &mut [PollFd::new(stdout.as_fd(), PollFlags::POLLIN)],
            timeout,
        ) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => {}
            Err(err) => return Err(err.into()),
        }
        let read = match stdout.read(&mut buffer) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if read == 0 {
            // A final unterminated line can also contain the marker.
            if is_hang_marker(&line)? {
                return Ok(MarkerRead::Found);
            }
            return Ok(if saw_complete_line && line.is_empty() {
                MarkerRead::Missing
            } else {
                MarkerRead::EarlyEof
            });
        }
        for fragment in buffer[..read].split_inclusive(|byte| *byte == b'\n') {
            line.extend_from_slice(fragment);
            if fragment.ends_with(b"\n") {
                if is_hang_marker(&line)? {
                    return Ok(MarkerRead::Found);
                }
                saw_complete_line = true;
                line.clear();
            }
        }
    }
}

fn is_hang_marker(line: &[u8]) -> io::Result<bool> {
    let line =
        std::str::from_utf8(line).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(line.trim_end() == HANG_READY_MARKER)
}

fn terminate_ready_fixture(child: &mut Child) -> ExitStatus {
    match child.try_wait() {
        Ok(None) => {}
        Ok(Some(status)) => panic!("hanging fixture exited before being killed: {status}"),
        Err(err) => {
            kill_and_reap(child);
            panic!("could not check whether the hanging fixture was still running: {err}");
        }
    }
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.id() as i32),
        nix::sys::signal::Signal::SIGTERM,
    );
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => return kill_and_reap(child),
        }
    }
}

fn kill_and_reap(child: &mut Child) -> ExitStatus {
    let _ = child.kill();
    child.wait().expect("reap killed hanging fixture")
}
