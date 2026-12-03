use std::path::Path;
use std::process::{Command, Output, Stdio};

use crate::run::Refused;

/// The complete Git command set used for package provenance.
fn git(project_dir: &Path, args: &[&str]) -> Result<Output, Refused> {
    if !matches!(
        args,
        ["rev-parse", "HEAD"] | ["log", "-1", "--format=%ct"] | ["status", "--porcelain"]
    ) {
        return Err(Refused(
            "unsupported Git command for package revision".into(),
        ));
    }
    Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.fsmonitor")
        .env("GIT_CONFIG_VALUE_0", "false")
        .stdin(Stdio::null())
        .arg("-C")
        .arg(project_dir)
        .args(args)
        .output()
        .map_err(|error| Refused(format!("cannot run Git: {error}")))
}

fn head(dir: &Path) -> Result<Option<String>, Refused> {
    let head = git(dir, &["rev-parse", "HEAD"])?;
    if !head.status.success() {
        if head.stderr.starts_with(b"fatal: not a git repository") {
            return Ok(None);
        }
        return Err(git_error("read the Git revision", &head));
    }
    let commit = std::str::from_utf8(&head.stdout).unwrap_or_default().trim();
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Refused("Git returned an invalid revision".into()));
    }
    Ok(Some(commit.to_owned()))
}

pub fn timestamp(dir: &Path) -> Result<Option<(String, i64)>, Refused> {
    let Some(commit) = head(dir)? else {
        return Ok(None);
    };
    let log = git(dir, &["log", "-1", "--format=%ct"])?;
    if !log.status.success() {
        return Err(git_error("read the Git commit time", &log));
    }
    let time = std::str::from_utf8(&log.stdout)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .ok_or_else(|| Refused("Git returned an invalid commit time".into()))?;
    if head(dir)?.as_ref() != Some(&commit) {
        return Err(Refused(
            "Git HEAD changed while checking package freshness".into(),
        ));
    }
    Ok(Some((commit, time)))
}

pub fn read(project: &Path) -> Result<(String, bool), Refused> {
    let dir = project
        .parent()
        .expect("an absolute project file has a parent");
    let Some(commit) = head(dir)? else {
        return Ok(("nogit".into(), false));
    };
    let status = git(dir, &["status", "--porcelain"])?;
    if !status.status.success() {
        return Err(git_error("read the Git worktree status", &status));
    }
    Ok((commit, !status.stdout.is_empty()))
}

fn git_error(action: &str, output: &Output) -> Refused {
    let detail = String::from_utf8_lossy(&output.stderr);
    Refused(format!("cannot {action}: {}", detail.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_revision_accepts_only_fixed_read_commands() {
        let dir = tempfile::tempdir().unwrap();
        for args in [
            &["rev-parse", "HEAD"][..],
            &["log", "-1", "--format=%ct"],
            &["status", "--porcelain"],
        ] {
            let output = git(dir.path(), args).unwrap();
            assert!(output.stderr.starts_with(b"fatal: not a git repository"));
        }
        for args in [
            &["diff"][..],
            &["rev-parse", "--show-toplevel"],
            &["status", "--porcelain", "extra"],
            &[],
        ] {
            let err = git(dir.path(), args).unwrap_err();
            assert!(err.0.contains("unsupported Git command"), "{err:?}");
        }
    }
}
