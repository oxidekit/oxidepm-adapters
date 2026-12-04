use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::caps::{spawn_group, supervise_row, Caps, Ended, MAX_WALL_SECS};
use crate::STOPPING;

pub(super) struct Git<'a> {
    pub program: &'a Path,
    pub home: &'a Path,
    pub tmp: &'a Path,
    pub started: Instant,
}

impl Git<'_> {
    pub fn head(&self, source: &Path, revision: &str) -> io::Result<String> {
        self.id(source, &format!("{revision}^{{commit}}"))
    }

    pub fn tree(&self, source: &Path, commit: &str) -> io::Result<String> {
        self.id(source, &format!("{commit}^{{tree}}"))
    }

    pub fn clone_repo(&self, source: &Path, target: &Path, commit: &str) -> io::Result<()> {
        self.git(
            self.home,
            &[
                "clone".into(),
                "--no-hardlinks".into(),
                "--no-checkout".into(),
                "--quiet".into(),
                "--template=".into(),
                "--".into(),
                source.as_os_str().into(),
                target.as_os_str().into(),
            ],
        )?;
        self.git(target, &["remote".into(), "remove".into(), "origin".into()])?;
        self.git(
            target,
            &[
                "checkout".into(),
                "--detach".into(),
                "--quiet".into(),
                commit.into(),
            ],
        )?;
        Ok(())
    }

    pub fn status(&self, target: &Path) -> io::Result<File> {
        self.git(
            target,
            &[
                "status".into(),
                "--porcelain=v1".into(),
                "--untracked-files=all".into(),
                "-z".into(),
            ],
        )
    }

    pub fn tracked(&self, target: &Path) -> io::Result<File> {
        self.git(target, &["ls-files".into(), "-z".into()])
    }

    fn id(&self, dir: &Path, revision: &str) -> io::Result<String> {
        let mut text = String::new();
        self.git(
            dir,
            &[
                "rev-parse".into(),
                "--verify".into(),
                "--end-of-options".into(),
                revision.into(),
            ],
        )?
        .take(128)
        .read_to_string(&mut text)?;
        let id = text.trim();
        if !matches!(id.len(), 40 | 64) || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(io::Error::other("git did not return a full object ID"));
        }
        Ok(id.into())
    }

    fn git(&self, dir: &Path, arguments: &[OsString]) -> io::Result<File> {
        let subcommand = arguments
            .first()
            .and_then(|argument| argument.to_str())
            .unwrap_or_default();
        if !matches!(
            subcommand,
            "rev-parse" | "clone" | "remote" | "checkout" | "status" | "ls-files"
        ) || (subcommand == "remote"
            && !matches!(arguments, [_, action, name] if action == "remove" && name == "origin"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "git subcommand is not allowed",
            ));
        }
        let mut command = Command::new(self.program);
        command
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "-C",
            ])
            .arg(dir)
            .args(arguments)
            .current_dir(self.home)
            .env_clear()
            .env("HOME", self.home)
            .env("TMPDIR", self.tmp)
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_OPTIONAL_LOCKS", "0");

        let left = MAX_WALL_SECS.saturating_sub(self.started.elapsed().as_secs());
        let caps = Caps::new(Some(left), None).map_err(io::Error::other)?;
        let mut output = tempfile::tempfile_in(self.tmp)?;
        let started = Instant::now();
        let mut child = spawn_group(&mut command, &output)?;
        let result = supervise_row(&mut child, &caps, started, || {
            Ok(STOPPING.load(Ordering::Relaxed))
        })?;
        if result.ended != Ended::Exited(0) {
            return Err(io::Error::other(format!(
                "git {subcommand} failed ({:?})",
                result.ended
            )));
        }
        output.seek(SeekFrom::Start(0))?;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_git_mutations_outside_the_fresh_clone_actions() {
        let dir = tempfile::tempdir().unwrap();
        let git = Git {
            program: Path::new("/unavailable"),
            home: dir.path(),
            tmp: dir.path(),
            started: Instant::now(),
        };
        for subcommand in ["push", "tag", "fetch", "remote"] {
            let error = git.git(dir.path(), &[subcommand.into()]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }
}
