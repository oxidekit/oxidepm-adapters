//! Program lookup and a clean environment for a campaign row.

use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::caps::{spawn_group, supervise_row, Caps, Supervised};

const PROGRAM_DIRS: [&str; 3] = ["/usr/local/bin", "/usr/bin", "/bin"];
const SYSTEM_LOCATIONS: [&str; 3] = ["/usr", "/bin", "/lib"];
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

fn executable_file(path: &Path) -> Option<Metadata> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: path is a live NUL-terminated string. This only checks access.
    let can_execute = unsafe {
        libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0
    };
    can_execute.then_some(metadata)
}

/// Resolve a program without using the adapter's environment.
pub fn resolve(program: &str, cwd: &Path) -> Result<PathBuf, String> {
    let name = checked_path(program)?;
    if program.contains('/') {
        let cwd = cwd.canonicalize().map_err(|e| e.to_string())?;
        let path = inside(program, &cwd)?;
        return if executable_file(&path).is_some() {
            Ok(path)
        } else {
            Err("program is not an executable regular file".into())
        };
    }

    resolve_system(name, &PROGRAM_DIRS, &SYSTEM_LOCATIONS).ok_or_else(|| {
        format!("program {program:?} is not executable in the system program directories")
    })
}

fn resolve_system(
    name: &Path,
    program_dirs: &[&str],
    system_locations: &[&str],
) -> Option<PathBuf> {
    // Keep the invocation path so multicall binaries can dispatch on its basename.
    program_dirs
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|candidate| {
            let Ok(target) = candidate.canonicalize() else {
                return false;
            };
            system_locations.iter().any(|root| target.starts_with(root))
                && executable_file(&target)
                    .is_some_and(|metadata| metadata.permissions().mode() & 0o022 == 0)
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
    run_row_with_stop(argv, dir, env, caps, log, on_spawn, || Ok(false))
}

pub(crate) fn run_row_with_stop(
    argv: &[OsString],
    dir: &Path,
    env: &Env,
    caps: &Caps,
    log: &File,
    on_spawn: impl FnOnce(u32) -> io::Result<()>,
    mut stop_requested: impl FnMut() -> io::Result<bool>,
) -> io::Result<Supervised> {
    let (program, args) = argv
        .split_first()
        .filter(|(program, _)| Path::new(program).is_absolute())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "expected a resolved program")
        })?;
    let mut command = Command::new(program);
    command.args(args).current_dir(dir).env_clear().envs(&env.0);
    let start = Instant::now();
    let mut child = spawn_group(&mut command, log)?;
    if let Err(error) = on_spawn(child.id()) {
        let _ = supervise_row(&mut child, caps, start, || Ok(true));
        return Err(error);
    }
    let mut next_check = Instant::now();
    supervise_row(&mut child, caps, start, || {
        if crate::STOPPING.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let now = Instant::now();
        if now < next_check {
            return Ok(false);
        }
        next_check = now + Duration::from_millis(250);
        stop_requested()
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::symlink;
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
        let sh = resolve("sh", cwd).unwrap();
        assert_eq!(sh.file_name().unwrap(), "sh");
        assert!(PROGRAM_DIRS
            .iter()
            .any(|dir| sh.parent() == Some(Path::new(dir))));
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

    fn fixture_output<T>(mut run: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        // A concurrent fork can briefly retain an inherited write descriptor.
        let mut result = run();
        for _ in 0..20 {
            match &result {
                Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(Duration::from_millis(50));
                    result = run();
                }
                _ => break,
            }
        }
        result
    }

    #[test]
    fn fixture_execution_retries_only_busy_errors() {
        let mut attempts = 0;
        fixture_output(|| {
            attempts += 1;
            if attempts < 3 {
                Err(io::Error::from_raw_os_error(libc::ETXTBSY))
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(attempts, 3);

        let mut attempts = 0;
        let error = fixture_output(|| {
            attempts += 1;
            Err::<(), _>(io::Error::from_raw_os_error(libc::ENOENT))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
        assert_eq!(attempts, 1);

        let mut attempts = 0;
        let error = fixture_output(|| {
            attempts += 1;
            Err::<(), _>(io::Error::from_raw_os_error(libc::ETXTBSY))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ETXTBSY));
        assert_eq!(attempts, 21);
    }

    #[test]
    fn system_programs_keep_the_invoked_name_for_dispatch() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("usr/bin");
        let target = root.path().join("usr/libexec/multicall");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir(target.parent().unwrap()).unwrap();
        let staged = target.with_extension("new");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .unwrap();
        file.write_all(b"#!/bin/sh\nprintf '%s\\n' \"${0##*/}\"\n")
            .unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o755))
            .unwrap();
        file.sync_all().unwrap();
        drop(file);
        fs::rename(staged, &target).unwrap();
        let alias = bin.join("fixture");
        symlink("../libexec/multicall", &alias).unwrap();

        let program = resolve_system(
            Path::new("fixture"),
            &[bin.to_str().unwrap()],
            &[root.path().join("usr").to_str().unwrap()],
        )
        .unwrap();
        assert_eq!(program, alias);
        let output = fixture_output(|| Command::new(&program).output()).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"fixture\n");
    }

    #[test]
    fn system_programs_refuse_writable_symlink_targets() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("usr/bin");
        fs::create_dir_all(&bin).unwrap();
        let target = bin.join("multicall");
        fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
        symlink("multicall", bin.join("fixture")).unwrap();
        for mode in [0o775, 0o757] {
            fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
            assert!(resolve_system(
                Path::new("fixture"),
                &[bin.to_str().unwrap()],
                &[root.path().join("usr").to_str().unwrap()],
            )
            .is_none());
        }
    }

    #[test]
    fn system_programs_refuse_symlink_chains_with_targets_outside_system_locations() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("usr/bin");
        let target = root.path().join("opt/multicall");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir(target.parent().unwrap()).unwrap();
        fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        symlink("../../opt/multicall", bin.join("dispatch")).unwrap();
        symlink("dispatch", bin.join("fixture")).unwrap();

        assert!(resolve_system(
            Path::new("fixture"),
            &[bin.to_str().unwrap()],
            &[root.path().join("usr").to_str().unwrap()],
        )
        .is_none());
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
