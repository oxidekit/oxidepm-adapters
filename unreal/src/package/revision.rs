use std::ffi::OsString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::run::Refused;

const MAX_EXCLUDE_BYTES: u64 = 64 * 1024;
static NEXT_STATUS_DIR: AtomicU64 = AtomicU64::new(0);

struct StatusRepo {
    dir: PathBuf,
    work_tree: PathBuf,
    objects: PathBuf,
    index: PathBuf,
}

impl Drop for StatusRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl StatusRepo {
    fn new(dir: &Path, commit: &str, state_dir: &Path) -> Result<Self, Refused> {
        let work_tree = git_path(dir, &["rev-parse", "--show-toplevel"])?;
        let objects = git_path(
            dir,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ],
        )?;
        let index = git_path(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )?;
        let exclude = git_path(
            dir,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "info/exclude",
            ],
        )?;

        let temp_dir = create_private_temp_dir(state_dir)?;
        let repo = Self {
            dir: temp_dir,
            work_tree,
            objects,
            index,
        };
        let io_err = |error: std::io::Error| Refused(format!("cannot prepare Git status: {error}"));
        fs::create_dir(repo.dir.join("refs")).map_err(io_err)?;
        fs::create_dir(repo.dir.join("objects")).map_err(io_err)?;
        fs::write(repo.dir.join("HEAD"), format!("{commit}\n")).map_err(io_err)?;
        if commit.len() == 64 {
            fs::write(
                repo.dir.join("config"),
                "[core]\n repositoryFormatVersion = 1\n[extensions]\n objectFormat = sha256\n",
            )
            .map_err(io_err)?;
        }
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&exclude)
        {
            Ok(file) => {
                let meta = file.metadata().map_err(io_err)?;
                if !meta.is_file() || meta.len() > MAX_EXCLUDE_BYTES {
                    return Err(Refused("Git exclude file exceeds the status limits".into()));
                }
                let mut bytes = Vec::new();
                file.take(MAX_EXCLUDE_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .map_err(io_err)?;
                if bytes.len() as u64 > MAX_EXCLUDE_BYTES {
                    return Err(Refused("Git exclude file exceeds the status limits".into()));
                }
                fs::create_dir(repo.dir.join("info")).map_err(io_err)?;
                fs::write(repo.dir.join("info/exclude"), bytes).map_err(io_err)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_err(error)),
        }
        Ok(repo)
    }
}

fn create_private_temp_dir(state_dir: &Path) -> Result<PathBuf, Refused> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = NEXT_STATUS_DIR.fetch_add(1, Ordering::Relaxed);
        let candidate = state_dir.join(format!(".git-status-{pid}-{seq}"));
        match DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(Refused(format!("cannot prepare Git status: {error}"))),
        }
    }
    Err(Refused(
        "cannot allocate temporary directory for Git status".into(),
    ))
}

/// The complete Git command set used for package provenance.
fn git(project_dir: &Path, args: &[&str], status: Option<&StatusRepo>) -> Result<Output, Refused> {
    if !matches!(
        args,
        ["rev-parse", "HEAD"]
            | ["rev-parse", "--show-toplevel"]
            | [
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects" | "index" | "info/exclude"
            ]
            | ["log", "-1", "--no-show-signature", "--format=%ct"]
            | ["status", "--porcelain", "--ignore-submodules=all"]
    ) {
        return Err(Refused(
            "unsupported Git command for package revision".into(),
        ));
    }
    let mut command = Command::new("/usr/bin/git");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "log.showSignature=false",
            "-c",
            "gpg.program=/bin/false",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
        ]);
    if let Some(status) = status {
        command
            .current_dir(&status.work_tree)
            .env("GIT_DIR", &status.dir)
            .env("GIT_WORK_TREE", &status.work_tree)
            .env("GIT_OBJECT_DIRECTORY", &status.objects)
            .env("GIT_INDEX_FILE", &status.index);
    } else {
        command.arg("-C").arg(project_dir);
    }
    command
        .args(args)
        .output()
        .map_err(|error| Refused(format!("cannot run Git: {error}")))
}

fn git_path(dir: &Path, args: &[&str]) -> Result<PathBuf, Refused> {
    let output = git(dir, args, None)?;
    if !output.status.success() {
        return Err(git_error("read Git repository paths", &output));
    }
    let raw = output
        .stdout
        .strip_suffix(b"\n")
        .unwrap_or(&output.stdout)
        .to_vec();
    let path = PathBuf::from(OsString::from_vec(raw));
    if !path.is_absolute() {
        return Err(Refused("Git did not return an absolute path".into()));
    }
    Ok(path)
}

fn head(dir: &Path) -> Result<Option<String>, Refused> {
    let head = git(dir, &["rev-parse", "HEAD"], None)?;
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
    let log = git(
        dir,
        &["log", "-1", "--no-show-signature", "--format=%ct"],
        None,
    )?;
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

pub fn read(project: &Path, state_dir: &Path) -> Result<(String, bool), Refused> {
    let dir = project
        .parent()
        .expect("an absolute project file has a parent");
    let Some(commit) = head(dir)? else {
        return Ok(("nogit".into(), false));
    };
    let status_repo = StatusRepo::new(dir, &commit, state_dir)?;
    let status = git(
        dir,
        &["status", "--porcelain", "--ignore-submodules=all"],
        Some(&status_repo),
    )?;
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
    use std::io::Write;

    use super::*;

    #[test]
    fn package_revision_accepts_only_fixed_read_commands() {
        let dir = tempfile::tempdir().unwrap();
        for args in [
            &["rev-parse", "HEAD"][..],
            &["rev-parse", "--show-toplevel"],
            &["log", "-1", "--no-show-signature", "--format=%ct"],
            &["status", "--porcelain", "--ignore-submodules=all"],
        ] {
            let output = git(dir.path(), args, None).unwrap();
            assert!(output.stderr.starts_with(b"fatal: not a git repository"));
        }
        for args in [
            &["diff"][..],
            &["rev-parse", "--git-dir"],
            &["status", "--porcelain", "extra"],
            &[],
        ] {
            let err = git(dir.path(), args, None).unwrap_err();
            assert!(err.0.contains("unsupported Git command"), "{err:?}");
        }
    }

    fn init_repo(dir: &Path) {
        for args in [
            &["init", "--quiet"][..],
            &["config", "user.name", "Test"],
            &["config", "user.email", "test@example.invalid"],
        ] {
            let out = Command::new("/usr/bin/git")
                .current_dir(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
    }

    #[test]
    fn timestamp_does_not_run_untrusted_gpg_program() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::write(dir.path().join("Sample.uproject"), "{}").unwrap();
        let out = Command::new("/usr/bin/git")
            .current_dir(dir.path())
            .args(["add", "Sample.uproject"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let out = Command::new("/usr/bin/git")
            .current_dir(dir.path())
            .args(["commit", "--quiet", "-m", "init"])
            .output()
            .unwrap();
        assert!(out.status.success());

        // Build a commit object with a gpgsig header so `git log` invokes gpg.program if signature display is enabled.
        let tree = String::from_utf8(
            Command::new("/usr/bin/git")
                .current_dir(dir.path())
                .args(["rev-parse", "HEAD^{tree}"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let signed_commit = format!(
            "tree {}\nauthor Test <test@example.invalid> 1700000000 +0000\ncommitter Test <test@example.invalid> 1700000000 +0000\ngpgsig -----BEGIN PGP SIGNATURE-----\n fake\n -----END PGP SIGNATURE-----\n\nsigned\n",
            tree.trim()
        );
        let mut child = Command::new("/usr/bin/git")
            .current_dir(dir.path())
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), signed_commit.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let oid = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        let out = Command::new("/usr/bin/git")
            .current_dir(dir.path())
            .args(["update-ref", "HEAD", &oid])
            .output()
            .unwrap();
        assert!(out.status.success());

        let marker = dir.path().join("gpg-ran");
        let script = dir.path().join("fake-gpg.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho ran > '{}'\nexit 0\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(".git/config"))
            .unwrap()
            .write_all(
                format!(
                    "\n[log]\n\tshowSignature = true\n[gpg]\n\tprogram = {}\n",
                    script.display()
                )
                .as_bytes(),
            )
            .unwrap();

        let (commit, ts) = timestamp(dir.path()).unwrap().expect("git commit");
        assert_eq!(commit, oid);
        assert_eq!(ts, 1_700_000_000);
        assert!(
            !marker.exists(),
            "timestamp must not invoke gpg.program from untrusted .git/config"
        );
    }

    #[test]
    fn read_does_not_run_untrusted_clean_filter() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::write(dir.path().join("Sample.uproject"), "{}").unwrap();
        std::fs::write(
            dir.path().join(".gitattributes"),
            "*.uproject filter=custom\n",
        )
        .unwrap();
        let out = Command::new("/usr/bin/git")
            .current_dir(dir.path())
            .args(["add", "Sample.uproject", ".gitattributes"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let out = Command::new("/usr/bin/git")
            .current_dir(dir.path())
            .args(["commit", "--quiet", "-m", "init"])
            .output()
            .unwrap();
        assert!(out.status.success());

        // Modify the tracked file with the same byte length so `git status` hashes it via filter.custom.clean.
        std::fs::write(dir.path().join("Sample.uproject"), "[]").unwrap();

        let marker = dir.path().join("filter-ran");
        let script = dir.path().join("fake-filter.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho ran > '{}'\ncat\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(".git/config"))
            .unwrap()
            .write_all(
                format!("\n[filter \"custom\"]\n\tclean = {}\n", script.display()).as_bytes(),
            )
            .unwrap();

        let state = tempfile::tempdir().unwrap();
        let (_commit, dirty) = read(&dir.path().join("Sample.uproject"), state.path()).unwrap();
        assert!(dirty, "modified tracked file must still report dirty");
        assert!(
            !marker.exists(),
            "read must not invoke filter.*.clean from untrusted .git/config"
        );
    }
}
