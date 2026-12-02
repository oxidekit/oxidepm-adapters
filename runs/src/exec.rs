//! Program lookup and a clean environment for a campaign row.

use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

use crate::caps::{spawn_group, supervise_row, Caps, Supervised};

const PROGRAM_DIRS: [&str; 3] = ["/usr/local/bin", "/usr/bin", "/bin"];
const CLEAN_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

fn checked_path(path: &str) -> Result<&Path, String> {
    let candidate = Path::new(path);
    if path.is_empty()
        || path.contains('\0')
        || candidate
            .components()
            .any(|part| part == Component::ParentDir)
    {
        return Err("paths must be nonempty and cannot contain NUL or '..'".into());
    }
    Ok(candidate)
}

/// Resolve a path under an already canonical working directory.
pub(crate) fn inside(path: &str, cwd: &Path) -> Result<PathBuf, String> {
    let path = checked_path(path)?;
    let resolved = cwd.join(path).canonicalize().map_err(|e| e.to_string())?;
    if !resolved.starts_with(cwd) {
        return Err("path is outside the working directory".into());
    }
    Ok(resolved)
}

fn executable(path: &Path) -> bool {
    if !fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: path is a live NUL-terminated string. This only checks access.
    unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

/// Resolve a program without using the adapter's environment.
pub fn resolve(program: &str, cwd: &Path) -> Result<PathBuf, String> {
    let name = checked_path(program)?;
    if program.contains('/') {
        let cwd = cwd.canonicalize().map_err(|e| e.to_string())?;
        let path = inside(program, &cwd)?;
        return if executable(&path) {
            Ok(path)
        } else {
            Err("program is not an executable regular file".into())
        };
    }

    PROGRAM_DIRS
        .iter()
        .filter_map(|dir| Path::new(dir).join(name).canonicalize().ok())
        .find(|path| PROGRAM_DIRS.iter().any(|dir| path.starts_with(dir)) && executable(path))
        .ok_or_else(|| {
            format!("program {program:?} is not executable in the system program directories")
        })
}

#[derive(Debug)]
pub struct Env(BTreeMap<OsString, OsString>);

impl Env {
    /// Set up the child's entire environment, with only explicitly declared additions.
    pub fn clean(
        spec_env: &BTreeMap<String, String>,
        home: &Path,
        tmp: &Path,
    ) -> Result<Self, String> {
        if spec_env.len() > 16 {
            return Err("a row can declare at most 16 environment variables".into());
        }
        let mut variables = BTreeMap::from([
            ("PATH".into(), CLEAN_PATH.into()),
            ("LANG".into(), "C.UTF-8".into()),
            ("HOME".into(), home.as_os_str().into()),
            ("TMPDIR".into(), tmp.as_os_str().into()),
        ]);
        for (name, value) in spec_env {
            if name.len() > 32
                || !name.starts_with(|c: char| c.is_ascii_uppercase())
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                || matches!(name.as_str(), "PATH" | "HOME" | "TMPDIR")
                || ["LD_", "DYLD_", "OXIDEPM_"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
            {
                return Err(format!("environment variable {name:?} is not allowed"));
            }
            if value.len() > 512 || value.contains('\0') {
                return Err(format!("invalid value for environment variable {name}"));
            }
            variables.insert(name.into(), value.into());
        }
        Ok(Self(variables))
    }
}

/// Start a resolved program. Call `on_spawn` before waiting so the caller can save its identity.
pub fn run_row(
    argv: &[OsString],
    dir: &Path,
    env: &Env,
    caps: &Caps,
    log: &File,
    on_spawn: impl FnOnce(u32) -> io::Result<()>,
) -> io::Result<Supervised> {
    let (program, args) = argv
        .split_first()
        .filter(|(program, _)| Path::new(program).is_absolute())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "expected a resolved program")
        })?;
    let mut command = Command::new(program);
    command.args(args).current_dir(dir).env_clear().envs(&env.0);
    let mut child = spawn_group(&mut command, log)?;
    if let Err(error) = on_spawn(child.id()) {
        let _ = supervise_row(&mut child, caps, &AtomicBool::new(true));
        return Err(error);
    }
    supervise_row(&mut child, caps, &crate::STOPPING)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;

    #[test]
    fn program_lookup_uses_the_working_tree_or_fixed_system_directories() {
        let project = tempfile::tempdir().unwrap();
        let cwd = project.path();
        let local = cwd.join("fixture");
        fs::write(&local, "#!/bin/sh\nprintf 'ok\\n'\n").unwrap();
        fs::set_permissions(&local, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(cwd.join("sub")).unwrap();
        fs::write(cwd.join("plain"), "plain").unwrap();
        symlink("/bin/sh", cwd.join("link")).unwrap();

        assert_eq!(resolve("./fixture", cwd).unwrap(), local);
        assert_eq!(resolve(local.to_str().unwrap(), cwd).unwrap(), local);
        assert_eq!(
            resolve("sh", cwd).unwrap(),
            fs::canonicalize("/bin/sh").unwrap()
        );
        for bad in [
            "../fixture",
            "sub/../fixture",
            "/bin/sh",
            "./link",
            "./sub",
            "./plain",
            "fixture",
            "sh\0",
            "",
        ] {
            assert!(resolve(bad, cwd).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn clean_environment_rejects_reserved_names_and_invalid_entries() {
        let dir = Path::new("/unused");
        for name in [
            "PATH",
            "HOME",
            "TMPDIR",
            "LD_PRELOAD",
            "DYLD_LIBRARY_PATH",
            "OXIDEPM_HOME",
            "lower",
            "3BAD",
            "BAD-NAME",
            "A12345678901234567890123456789012",
        ] {
            let env = BTreeMap::from([(name.into(), "value".into())]);
            assert!(Env::clean(&env, dir, dir).is_err(), "{name}");
        }
        for value in ["a\0b".into(), "x".repeat(513)] {
            let env = BTreeMap::from([("VALUE".into(), value)]);
            assert!(Env::clean(&env, dir, dir).is_err());
        }
        let env = (0..17)
            .map(|i| (format!("VALUE_{i}"), String::new()))
            .collect();
        assert!(Env::clean(&env, dir, dir).is_err());
        let env = (0..16)
            .map(|i| (format!("VALUE_{i}"), "x".repeat(512)))
            .collect();
        assert!(Env::clean(&env, dir, dir).is_ok());
    }

    #[test]
    fn row_runs_with_only_the_clean_environment() {
        const MARKER: &str = "RUNS_TEST_ADAPTER_MARKER";
        if std::env::var_os(MARKER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "exec::tests::row_runs_with_only_the_clean_environment",
                ])
                .env(MARKER, "inherited")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let cwd = project.path();
        let home = cwd.join("home");
        let tmp = cwd.join("tmp");
        let env = Env::clean(
            &BTreeMap::from([("FIXTURE_VALUE".into(), "yes".into())]),
            &home,
            &tmp,
        )
        .unwrap();
        let log_path = cwd.join("log");
        let log = File::create(&log_path).unwrap();
        let argv = [resolve("env", cwd).unwrap().into_os_string()];
        let result = run_row(
            &argv,
            cwd,
            &env,
            &Caps::new(Some(5), None).unwrap(),
            &log,
            |pid| {
                assert!(pid > 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(result.ended, crate::caps::Ended::Exited(0));
        let output = fs::read_to_string(log_path).unwrap();
        let values: BTreeMap<_, _> = output
            .lines()
            .map(|line| line.split_once('=').unwrap())
            .collect();
        assert_eq!(
            values,
            BTreeMap::from([
                ("PATH", "/usr/local/bin:/usr/bin:/bin"),
                ("LANG", "C.UTF-8"),
                ("HOME", home.to_str().unwrap()),
                ("TMPDIR", tmp.to_str().unwrap()),
                ("FIXTURE_VALUE", "yes"),
            ])
        );
    }
}
