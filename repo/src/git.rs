use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
use rustix::process::{geteuid, kill_process_group, waitid, Pid, Signal, WaitId, WaitIdOptions};

pub(crate) const OUTPUT_CAP: usize = 4 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(20);
const FLAGS: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.file.allow=user",
    "-c",
    "core.fsmonitor=",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.commitGraph=false",
    "-c",
    "core.multiPackIndex=false",
    "-c",
    "fetch.fsckObjects=true",
    "--no-pager",
];

pub(crate) struct Git {
    program: PathBuf,
    state: PathBuf,
}

pub(crate) struct Repository<'a> {
    pub git: &'a Git,
    pub dir: PathBuf,
}

impl Git {
    pub fn new(state: &Path) -> Result<Self, String> {
        let uid = geteuid().as_raw();
        let program = ["/usr/bin/git", "/usr/local/bin/git"]
            .into_iter()
            .map(Path::new)
            .find(|path| {
                fs::symlink_metadata(path).is_ok_and(|m| {
                    m.is_file()
                        && m.mode() & 0o111 != 0
                        && ((m.uid() == 0 && m.mode() & 0o022 == 0)
                            || (m.uid() == uid && m.mode() & 0o222 == 0))
                })
            })
            .ok_or(
                "cannot find an executable Git installation with trusted ownership and permissions",
            )?;
        Ok(Self {
            program: program.into(),
            state: state.into(),
        })
    }

    pub fn open(&self, path: &Path) -> Result<Repository<'_>, String> {
        if !path.is_absolute() || path.canonicalize().ok().as_deref() != Some(path) {
            return Err("repository path must be absolute, canonical and accessible".into());
        }
        let dot_git = path.join(".git");
        let dir = match fs::symlink_metadata(&dot_git) {
            Ok(m) if m.is_dir() => dot_git,
            Ok(_) => return Err("repository .git must be a real directory".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => path.to_path_buf(),
            Err(e) => return Err(format!("cannot open repository directory: {e}")),
        };
        for name in ["objects", "refs"] {
            if !fs::symlink_metadata(dir.join(name)).is_ok_and(|m| m.is_dir()) {
                return Err("repository must have local objects and refs directories".into());
            }
        }
        let config = dir.join("config");
        if !fs::symlink_metadata(&config).is_ok_and(|m| m.is_file()) {
            return Err("repository config must be a regular file".into());
        }
        for name in [
            "commondir",
            "objects/info/alternates",
            "objects/info/http-alternates",
        ] {
            match fs::symlink_metadata(dir.join(name)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(format!("cannot inspect repository {name}: {e}")),
                Ok(_) => return Err(format!("repository uses unsupported {name}")),
            }
        }

        let settings = self.run(
            None,
            "config",
            [
                OsStr::new("--file"),
                config.as_os_str(),
                OsStr::new("--no-includes"),
                OsStr::new("--null"),
                OsStr::new("--list"),
            ],
            &[],
        )?;
        for entry in nul_fields(&settings)? {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            let refused = matches!(
                key,
                "core.fsmonitor"
                    | "core.sshcommand"
                    | "core.pager"
                    | "core.alternaterefscommand"
                    | "diff.external"
                    | "include.path"
            ) || key.starts_with("includeif.")
                || key.starts_with("filter.") && key.ends_with(".process")
                || key.starts_with("remote.") && key.ends_with(".promisor")
                || key.starts_with("extensions.")
                    && !matches!(
                        (key, value),
                        ("extensions.objectformat", "sha1" | "sha256")
                            | ("extensions.refstorage", "files")
                    );
            if refused {
                return Err(format!("repository config sets unsupported key {key:?}"));
            }
        }
        Ok(Repository { git: self, dir })
    }

    fn build_command<S: AsRef<OsStr>>(
        &self,
        dir: Option<&Path>,
        action: &str,
        args: impl IntoIterator<Item = S>,
    ) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.current_dir(&self.state)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("HOME", &self.state)
            .env("LANG", "C");
        if let Some(exec_dir) = self.program.parent() {
            let mut flag = OsString::from("--exec-path=");
            flag.push(exec_dir);
            cmd.arg(flag);
        }
        cmd.args(FLAGS);
        if let Some(dir) = dir.or_else(|| (action == "config").then_some(Path::new("/dev/null"))) {
            cmd.arg("--git-dir").arg(dir);
        }
        cmd.arg(action).args(args);
        cmd
    }

    pub fn run<S: AsRef<OsStr>>(
        &self,
        dir: Option<&Path>,
        action: &str,
        args: impl IntoIterator<Item = S>,
        input: &[u8],
    ) -> Result<Vec<u8>, String> {
        let cmd = self.build_command(dir, action, args);
        run(cmd, input).map_err(|e| format!("git {action}: {e}"))
    }
}

impl Repository<'_> {
    pub fn run<S: AsRef<OsStr>>(
        &self,
        action: &str,
        args: impl IntoIterator<Item = S>,
        input: &[u8],
    ) -> Result<Vec<u8>, String> {
        self.git.run(Some(&self.dir), action, args, input)
    }

    pub fn commit(&self, revision: &str) -> Result<String, String> {
        if revision.is_empty()
            || revision.len() > 1024
            || revision
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == ':')
        {
            return Err("invalid Git revision".into());
        }
        self.oid(&format!("{revision}^{{commit}}"))
    }

    pub fn oid(&self, revision: &str) -> Result<String, String> {
        let output = self.run("rev-parse", ["--verify", "--end-of-options", revision], &[])?;
        let oid = as_text(&output)?.trim_end_matches('\n');
        if !is_oid(oid) {
            return Err("invalid Git object ID".into());
        }
        Ok(oid.into())
    }
}

pub(crate) fn is_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64)
        && oid
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

pub(crate) fn as_text(bytes: &[u8]) -> Result<&str, String> {
    std::str::from_utf8(bytes).map_err(|_| "Git returned data that is not UTF-8".into())
}

pub(crate) fn nul_fields(bytes: &[u8]) -> Result<impl Iterator<Item = &str>, String> {
    let body = if bytes.is_empty() {
        bytes
    } else {
        bytes.strip_suffix(b"\0").ok_or("unterminated Git output")?
    };
    Ok(as_text(body)?.split_terminator('\0'))
}

fn run(mut cmd: Command, mut input: &[u8]) -> Result<Vec<u8>, String> {
    let (out, out_writer) = io::pipe().map_err(|e| e.to_string())?;
    let (err, err_writer) = io::pipe().map_err(|e| e.to_string())?;
    let (in_reader, writer) = io::pipe().map_err(|e| e.to_string())?;
    for fd in [out.as_fd(), err.as_fd(), writer.as_fd()] {
        fcntl_setfl(
            fd,
            fcntl_getfl(fd).map_err(|e| e.to_string())? | OFlags::NONBLOCK,
        )
        .map_err(|e| e.to_string())?;
    }
    cmd.stdin(if input.is_empty() {
        Stdio::null()
    } else {
        Stdio::from(in_reader)
    })
    .stdout(out_writer)
    .stderr(err_writer)
    .process_group(0);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    drop(cmd);
    let pid = Pid::from_child(&child);
    let mut stdout = Vec::new();
    let mut pipes = [Some(out), Some(err)];
    let mut writer = (!input.is_empty()).then_some(writer);
    let deadline = Instant::now() + DEADLINE;
    let mut bytes = 0;
    let mut exited = false;

    let captured = (|| {
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or("deadline exceeded")?;
            if !exited
                && waitid(
                    WaitId::Pid(pid),
                    WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
                )
                .map_err(|e| e.to_string())?
                .is_some()
            {
                // Keep the group leader unreaped until the signal has been sent.
                let _ = kill_process_group(pid, Signal::KILL);
                exited = true;
                writer = None;
            }
            if exited && pipes.iter().all(Option::is_none) {
                return Ok(());
            }
            let (ready, write_ready) = poll_pipes(&pipes, writer.as_ref(), remaining)?;
            for (index, pipe) in pipes.iter_mut().enumerate() {
                if !ready[index] {
                    continue;
                }
                let mut buf = [0u8; 8192];
                match pipe.as_mut().expect("polled pipe").read(&mut buf) {
                    Ok(0) => *pipe = None,
                    Ok(n) => {
                        bytes += n;
                        if bytes > OUTPUT_CAP {
                            return Err("output exceeds 4 MiB".to_string());
                        }
                        if index == 0 {
                            stdout.extend_from_slice(&buf[..n]);
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
            if write_ready {
                match writer.as_mut().expect("polled pipe").write(input) {
                    Ok(n) => {
                        input = &input[n..];
                        if input.is_empty() {
                            writer = None;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => writer = None,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
    })();

    if !exited {
        let _ = kill_process_group(pid, Signal::KILL);
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    captured?;
    if status.success() {
        Ok(stdout)
    } else {
        Err(format!("command failed ({status})"))
    }
}

fn poll_pipes(
    readers: &[Option<io::PipeReader>; 2],
    writer: Option<&io::PipeWriter>,
    remaining: Duration,
) -> Result<([bool; 2], bool), String> {
    let mut fds: Vec<_> = readers
        .iter()
        .flatten()
        .map(|fd| PollFd::new(fd, PollFlags::IN))
        .collect();
    if let Some(writer) = writer {
        fds.push(PollFd::new(writer, PollFlags::OUT));
    }
    let duration = remaining.min(Duration::from_millis(50));
    let timeout = Timespec::try_from(duration).map_err(|e| e.to_string())?;
    match poll(&mut fds, Some(&timeout)) {
        Ok(_) => {
            let mut results = fds.iter().map(|fd| !fd.revents().is_empty());
            let read_ready = readers
                .each_ref()
                .map(|r| r.is_some() && results.next().unwrap_or(false));
            Ok((read_ready, results.next().unwrap_or(false)))
        }
        Err(rustix::io::Errno::INTR) => Ok(([false; 2], false)),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_runner_pins_exec_path_to_program_directory() {
        let state = tempfile::tempdir().unwrap();
        let git = Git::new(state.path()).unwrap();
        let expected_dir = git.program.parent().expect("git program has parent dir");
        let mut expected_flag = OsString::from("--exec-path=");
        expected_flag.push(expected_dir);

        let cmd = git.build_command(None, "bundle", ["create"]);
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert!(
            args.contains(&expected_flag.as_os_str()),
            "expected {expected_flag:?} in {args:?}"
        );
    }
}
