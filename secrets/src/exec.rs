//! Run one approved command with a secret on its standard input.
//!
//! The value is written to the stdin pipe of the exact policy argv and nowhere else: not to
//! argv, the environment, a file or any record. Output is shown only after every occurrence of
//! the value, and of each line of a multi-line value, has been replaced. The command runs
//! confined (see [`crate::confine`]) in a private working directory of its own.

use std::fs::{self, DirBuilder, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use oxidepm_adapter_kit::scrub::clean_line;
use rustix::process::{kill_process_group, waitid, Pid, Signal, WaitId, WaitIdOptions};
use zeroize::Zeroizing;

use crate::confine::{self, Confined};
use crate::{Secret, State};

/// The longest an approved command may run, whatever the policy TTL.
pub(crate) const MAX_RUN: Duration = Duration::from_secs(60);
/// The pause between asking the command's group to stop and ending it.
const GRACE: Duration = Duration::from_secs(2);
/// How long output is still read after the command's group has ended.
const DRAIN: Duration = Duration::from_secs(1);
const OUTPUT_BYTES: usize = 64 * 1024;
const OUTPUT_LINES: usize = 200;
const LINE_CHARS: usize = 4096;
/// Output is passed on in a few larger pieces rather than line by line.
const CHUNK_BYTES: usize = 16 * 1024;
const RUN_DIR: &str = "run";
const REDACTED: &[u8] = b"<redacted>";

/// Whether a policy may name `program`. Paths that exist are resolved and checked as at run
/// time, except that a link is allowed here and refused when the command is used.
pub(crate) fn allowed_in_policy(state: &State, program: &str) -> bool {
    let path = Path::new(program);
    if !outside_private_places(state.path(), path) {
        return false;
    }
    match fs::canonicalize(path) {
        Ok(real) => outside_private_places(state.path(), &real) && trusted(&real, state.uid()),
        Err(_) => true,
    }
}

/// Whether `program` can be started now: it resolves to itself (no links), is an executable
/// regular file in ELF format, and neither it nor a directory above it can be replaced by
/// another user.
pub(crate) fn runnable(state: &State, program: &str) -> bool {
    let path = Path::new(program);
    let Ok(real) = fs::canonicalize(path) else {
        return false;
    };
    real == path
        && outside_private_places(state.path(), &real)
        && trusted(&real, state.uid())
        && fs::metadata(&real)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        && confine::elf_loader(&real)
            .is_ok_and(|loader| loader.is_none_or(|loader| trusted(&loader, state.uid())))
}

fn outside_private_places(state: &Path, path: &Path) -> bool {
    let real_state = fs::canonicalize(state).ok();
    path.is_absolute()
        && !path.starts_with(state)
        && !real_state.is_some_and(|real| path.starts_with(real))
        && !path
            .components()
            .any(|part| part == Component::Normal(".password-store".as_ref()))
}

fn trusted(real: &Path, uid: u32) -> bool {
    real.ancestors().all(|path| {
        fs::metadata(path)
            .is_ok_and(|meta| meta.mode() & 0o022 == 0 && (meta.uid() == 0 || meta.uid() == uid))
    })
}

/// An empty private working directory with a random name, made for each run inside the
/// adapter's run directory. Whatever an earlier run left there is removed first.
pub(crate) fn fresh_run_dir(state: &State) -> Option<PathBuf> {
    let runs = state.path().join(RUN_DIR);
    clear_run_dir(state);
    private_dir(&runs, state.uid())?;
    let mut random = [0u8; 16];
    rustix::rand::getrandom(&mut random, rustix::rand::GetRandomFlags::empty()).ok()?;
    let name: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let dir = runs.join(name);
    private_dir(&dir, state.uid())?;
    Some(dir)
}

/// Create `dir` with mode 0700 and check that it is a new empty directory of `uid`.
fn private_dir(dir: &Path, uid: u32) -> Option<()> {
    DirBuilder::new().mode(0o700).create(dir).ok()?;
    fs::set_permissions(dir, Permissions::from_mode(0o700)).ok()?;
    let meta = fs::symlink_metadata(dir).ok()?;
    let empty = fs::read_dir(dir).ok()?.next().is_none();
    (meta.is_dir() && meta.uid() == uid && meta.mode() & 0o7777 == 0o700 && empty).then_some(())
}

/// Remove whatever a command left in its working directory.
pub(crate) fn clear_run_dir(state: &State) {
    let dir = state.path().join(RUN_DIR);
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {
            restore_dir_modes(&dir, state.uid());
            let _ = fs::remove_dir_all(&dir);
        }
        Ok(_) => {
            let _ = fs::remove_file(&dir);
        }
        Err(_) => {}
    }
}

/// Restore `0o700` on owned directories under `root` without following symlinks so a
/// confined command cannot leave an unremovable read-only directory behind.
fn restore_dir_modes(root: &Path, uid: u32) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        if meta.uid() == uid && (meta.mode() & 0o700) != 0o700 {
            let _ = fs::set_permissions(&dir, Permissions::from_mode(0o700));
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                stack.push(path);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

pub(crate) struct Approved {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub limit: Duration,
    /// The thread, already restricted, that starts the command.
    pub confined: Confined,
}

#[derive(Debug, Default)]
pub(crate) struct Outcome {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub duration: Duration,
    pub output_bytes: u64,
    pub truncated: bool,
}

/// Start the command, give it the value and wait for it. `Err` means it did not start.
pub(crate) fn run(
    command: Approved,
    secret: &Secret,
    show: &mut dyn FnMut(Stream, String),
) -> std::io::Result<Outcome> {
    let mut start = Command::new(&command.program);
    start
        .args(&command.args)
        .current_dir(&command.cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command.confined.spawn(start)?;
    let started = Instant::now();
    let group = Pid::from_child(&child);
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let nonblocking = [
        stdin
            .as_ref()
            .map(|pipe| rustix::io::ioctl_fionbio(pipe.as_fd(), true)),
        stdout
            .as_ref()
            .map(|pipe| rustix::io::ioctl_fionbio(pipe.as_fd(), true)),
        stderr
            .as_ref()
            .map(|pipe| rustix::io::ioctl_fionbio(pipe.as_fd(), true)),
    ];
    if nonblocking.iter().any(|set| !matches!(set, Some(Ok(())))) {
        end_group(group, &mut child);
        return Err(std::io::Error::other(
            "cannot configure the command's pipes",
        ));
    }

    let value = secret.bytes();
    let mut capture = Capture::new(secret);
    let mut written = 0;
    let mut outcome = Outcome::default();
    let deadline = started + command.limit;
    let mut stopping: Option<Instant> = None;
    loop {
        let mut busy = false;
        if let Some(pipe) = &mut stdin {
            match pipe.write(&value[written..]) {
                Ok(count) => {
                    written += count;
                    busy = true;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => busy = true,
                // The command closed its input or ended; it gets nothing more.
                Err(_) => written = value.len(),
            }
            if written == value.len() {
                // Closing the pipe is the end of the value.
                stdin = None;
            }
        }
        busy |= capture.read(&mut stdout, Stream::Stdout, show);
        busy |= capture.read(&mut stderr, Stream::Stderr, show);
        if exited(group) {
            break;
        }
        let now = Instant::now();
        match stopping {
            None if now >= deadline => {
                outcome.timed_out = true;
                stdin = None;
                let _ = kill_process_group(group, Signal::TERM);
                stopping = Some(now);
            }
            Some(asked) if now >= asked + GRACE => {
                let _ = kill_process_group(group, Signal::KILL);
            }
            _ => {}
        }
        if !busy {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // The leader is a zombie until it is reaped, so its group ID still names this group.
    // Whatever it left running there ends with it.
    drop(stdin);
    let _ = kill_process_group(group, Signal::KILL);
    let status = child.wait()?;
    outcome.duration = started.elapsed();
    let drain_until = Instant::now() + DRAIN;
    while (stdout.is_some() || stderr.is_some()) && Instant::now() < drain_until {
        let busy = capture.read(&mut stdout, Stream::Stdout, show)
            | capture.read(&mut stderr, Stream::Stderr, show);
        if !busy {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if stdout.is_some() || stderr.is_some() {
        // A process outside the group still holds the output open.
        outcome.truncated = true;
    }
    capture.finish(show);
    outcome.exit_code = status.code();
    outcome.signal = status.signal();
    outcome.output_bytes = capture.total;
    outcome.truncated |= capture.truncated;
    Ok(outcome)
}

/// Whether the leader has ended. It stays unreaped, so its group cannot be reused meanwhile.
fn exited(group: Pid) -> bool {
    !matches!(
        waitid(
            WaitId::Pid(group),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ),
        Ok(None)
    )
}

fn end_group(group: Pid, child: &mut Child) {
    let _ = kill_process_group(group, Signal::KILL);
    let _ = child.wait();
}

/// Bounded, redacted line capture of both output streams.
struct Capture {
    patterns: Vec<Zeroizing<Vec<u8>>>,
    pending: [Zeroizing<Vec<u8>>; 2],
    skipping: [bool; 2],
    shown: [String; 2],
    shown_bytes: usize,
    shown_lines: usize,
    total: u64,
    truncated: bool,
}

impl Capture {
    fn new(secret: &Secret) -> Self {
        Self {
            patterns: patterns(secret.bytes()),
            pending: Default::default(),
            skipping: [false; 2],
            shown: Default::default(),
            shown_bytes: 0,
            shown_lines: 0,
            total: 0,
            truncated: false,
        }
    }

    /// Read what is available. `true` when anything was read or the stream ended.
    fn read<R: Read>(
        &mut self,
        pipe: &mut Option<R>,
        stream: Stream,
        show: &mut dyn FnMut(Stream, String),
    ) -> bool {
        let Some(reader) = pipe else { return false };
        let mut chunk = Zeroizing::new([0u8; 8192]);
        match reader.read(&mut chunk[..]) {
            Ok(0) => {
                *pipe = None;
                let index = stream as usize;
                if !self.pending[index].is_empty() || self.skipping[index] {
                    self.end_line(stream, show);
                }
                true
            }
            Ok(count) => {
                self.total += count as u64;
                for &byte in &chunk[..count] {
                    self.push(stream, byte, show);
                }
                true
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => false,
            Err(error) if error.kind() == ErrorKind::Interrupted => true,
            Err(_) => {
                *pipe = None;
                self.truncated = true;
                true
            }
        }
    }

    fn push(&mut self, stream: Stream, byte: u8, show: &mut dyn FnMut(Stream, String)) {
        let index = stream as usize;
        if byte == b'\n' {
            self.end_line(stream, show);
            return;
        }
        if self.skipping[index] {
            return;
        }
        if self.pending[index].len() == OUTPUT_BYTES {
            // A line this long cannot be shown whole, and a cut could split the value.
            self.pending[index].clear();
            self.skipping[index] = true;
            self.truncated = true;
            return;
        }
        self.pending[index].push(byte);
    }

    fn end_line(&mut self, stream: Stream, show: &mut dyn FnMut(Stream, String)) {
        let index = stream as usize;
        if std::mem::take(&mut self.skipping[index]) {
            return;
        }
        let line = std::mem::take(&mut self.pending[index]);
        let redacted = redact(&line, &self.patterns);
        let text = String::from_utf8_lossy(&redacted);
        if text.chars().count() > LINE_CHARS {
            self.truncated = true;
        }
        let mut clean = clean_line(&text, LINE_CHARS);
        clean.push('\n');
        if self.shown_lines >= OUTPUT_LINES || self.shown_bytes + clean.len() > OUTPUT_BYTES {
            self.truncated = true;
            return;
        }
        self.shown_lines += 1;
        self.shown_bytes += clean.len();
        self.shown[index].push_str(&clean);
        if self.shown[index].len() >= CHUNK_BYTES {
            show(stream, std::mem::take(&mut self.shown[index]));
        }
    }

    fn finish(&mut self, show: &mut dyn FnMut(Stream, String)) {
        for stream in [Stream::Stdout, Stream::Stderr] {
            if !self.pending[stream as usize].is_empty() {
                self.end_line(stream, show);
            }
            let text = std::mem::take(&mut self.shown[stream as usize]);
            if !text.is_empty() {
                show(stream, text);
            }
        }
    }
}

/// The whole value and each nonempty line of it, longest first.
fn patterns(value: &[u8]) -> Vec<Zeroizing<Vec<u8>>> {
    let mut patterns: Vec<Zeroizing<Vec<u8>>> = vec![Zeroizing::new(value.to_vec())];
    for line in value.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if !line.is_empty() && !patterns.iter().any(|known| known.as_slice() == line) {
            patterns.push(Zeroizing::new(line.to_vec()));
        }
    }
    patterns.retain(|pattern| !pattern.is_empty());
    patterns.sort_by_key(|pattern| std::cmp::Reverse(pattern.len()));
    patterns
}

/// Replace every run of bytes covered by a pattern with one marker.
fn redact(line: &[u8], patterns: &[Zeroizing<Vec<u8>>]) -> Zeroizing<Vec<u8>> {
    let mut covered = vec![false; line.len()];
    for pattern in patterns {
        if pattern.len() > line.len() {
            continue;
        }
        for (start, window) in line.windows(pattern.len()).enumerate() {
            if window == pattern.as_slice() {
                covered[start..start + pattern.len()].fill(true);
            }
        }
    }
    let mut out = Zeroizing::new(Vec::with_capacity(line.len()));
    let mut index = 0;
    while index < line.len() {
        if covered[index] {
            out.extend_from_slice(REDACTED);
            while index < line.len() && covered[index] {
                index += 1;
            }
        } else {
            out.push(line[index]);
            index += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redacted(line: &str, value: &str) -> String {
        String::from_utf8(redact(line.as_bytes(), &patterns(value.as_bytes())).to_vec()).unwrap()
    }

    #[test]
    fn every_occurrence_and_every_line_of_the_value_is_replaced() {
        assert_eq!(
            redacted("a sample-value b sample-value", "sample-value"),
            "a <redacted> b <redacted>"
        );
        assert_eq!(
            redacted("second-line then first-line", "first-line\r\nsecond-line"),
            "<redacted> then <redacted>"
        );
        assert_eq!(
            redacted("overlapping aaaa", "aaa"),
            "overlapping <redacted>"
        );
        assert_eq!(redacted("nothing here", "sample-value"), "nothing here");
    }

    #[test]
    fn patterns_skip_empty_lines_and_put_the_longest_first() {
        let found = patterns(b"one-line\n\nsecond-line\n");
        let found: Vec<&[u8]> = found.iter().map(|pattern| pattern.as_slice()).collect();
        assert_eq!(
            found,
            [
                &b"one-line\n\nsecond-line\n"[..],
                b"second-line",
                b"one-line"
            ]
        );
    }

    #[test]
    fn clear_run_dir_removes_readonly_nested_dirs_without_following_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir(&state_dir).unwrap();
        fs::set_permissions(&state_dir, Permissions::from_mode(0o700)).unwrap();
        let state = State::open(&state_dir).unwrap();

        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"keep").unwrap();
        fs::set_permissions(&outside, Permissions::from_mode(0o500)).unwrap();

        let run_dir = fresh_run_dir(&state).unwrap();
        let sub = run_dir.join("sub");
        let nested = sub.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("leaf"), b"leaf").unwrap();
        std::os::unix::fs::symlink(&outside, run_dir.join("escape")).unwrap();
        fs::set_permissions(&nested, Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&sub, Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(&run_dir, Permissions::from_mode(0o500)).unwrap();

        clear_run_dir(&state);
        assert!(!state.path().join(RUN_DIR).exists());
        assert!(fresh_run_dir(&state).is_some());

        let outside_mode = fs::symlink_metadata(&outside).unwrap().mode() & 0o777;
        assert_eq!(outside_mode, 0o500);
        // Restore so tempdir cleanup can delete `outside`.
        fs::set_permissions(&outside, Permissions::from_mode(0o700)).unwrap();
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"keep");
    }

    #[test]
    fn capture_eof_does_not_emit_spurious_blank_line() {
        let secret = Secret::from_bytes(b"secret-marker".to_vec());
        for (input, expected, expected_lines) in [
            (&b""[..], "", 0),
            (&b"hello\n"[..], "hello\n", 1),
            (&b"no-newline"[..], "no-newline\n", 1),
            (&b"a\n\nb\n"[..], "a\n\nb\n", 3),
        ] {
            let mut capture = Capture::new(&secret);
            let mut reader = Some(std::io::Cursor::new(input));
            let mut out = String::new();
            let mut show = |_stream, text: String| out.push_str(&text);
            while reader.is_some() {
                capture.read(&mut reader, Stream::Stdout, &mut show);
            }
            capture.finish(&mut show);
            assert_eq!(out, expected, "input={input:?}");
            assert_eq!(capture.shown_lines, expected_lines, "input={input:?}");
        }
    }
}
