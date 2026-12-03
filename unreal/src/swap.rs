//! Temporary replacement of a project's packaging configuration.

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{self as at, Mode, OFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::package::record;
use crate::run::{self, Refused};

const DEFAULT_TARGET: &str = "Config/DefaultEngine.ini";
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Config {
    low: PathBuf,
    target: PathBuf,
    pub low_sha256: String,
    pub original_sha256: String,
    mode: u32,
}

impl Config {
    pub(crate) fn validate(
        cwd: &Path,
        project: &Path,
        low: &Path,
        target: Option<&Path>,
    ) -> Result<Self, Refused> {
        let target = run::inside(
            project,
            target.unwrap_or_else(|| Path::new(DEFAULT_TARGET)),
            "--swap-target",
        )?;
        let target = resolve_target(project, &target)
            .map_err(|err| Refused(format!("--swap-target {}: {err}", target.display())))?;
        if target.to_str().is_none() {
            return Err(Refused("--swap-target must have a UTF-8 path".into()));
        }
        let low = run::inside(cwd, low, "--low-config")?;
        let low = low
            .canonicalize()
            .map_err(|error| Refused(format!("--low-config {}: {error}", low.display())))?;
        if low.to_str().is_none() {
            return Err(Refused("--low-config must have a UTF-8 path".into()));
        }
        if !low.starts_with(project) {
            return Err(Refused(format!(
                "--low-config {} leads outside the project directory",
                low.display()
            )));
        }
        let (original, replacement) = read_inputs(cwd, project, &target, &low)?;
        Ok(Self {
            low,
            target,
            low_sha256: replacement.sha256(),
            original_sha256: original.sha256(),
            mode: original.mode(),
        })
    }
}

fn read_inputs(
    cwd: &Path,
    project: &Path,
    target: &Path,
    low: &Path,
) -> Result<(Snapshot, Snapshot), Refused> {
    let target_dir = open_target_dir(cwd, project, target)
        .map_err(|err| Refused(format!("--swap-target {}: {err}", target.display())))?;
    let original = read_config(&target_dir, file_name(target)?)
        .map_err(|err| Refused(format!("--swap-target {}: {err}", target.display())))?;
    if !valid_mode(original.mode()) {
        return Err(Refused(format!(
            "--swap-target {} must have ordinary permissions without world write access",
            target.display()
        )));
    }
    if !low.starts_with(project) {
        return Err(Refused(
            "--low-config must stay inside the project directory".into(),
        ));
    }
    let replacement = (|| {
        let dir = open_parent(cwd, low)?;
        read_config(&dir, name(low)?)
    })()
    .map_err(|err| Refused(format!("--low-config {}: {err}", low.display())))?;
    if original.meta.dev() == replacement.meta.dev()
        && original.meta.ino() == replacement.meta.ino()
    {
        return Err(Refused(
            "--low-config and --swap-target refer to the same file".into(),
        ));
    }
    Ok((original, replacement))
}

fn valid_mode(mode: u32) -> bool {
    mode & !0o775 == 0
}

fn resolve_target(project: &Path, target: &Path) -> io::Result<PathBuf> {
    check_target_path(project, target)?;
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("target has no parent directory"))?;
    let resolved = parent.canonicalize()?.join(name(target)?);
    check_target_path(project, &resolved)?;
    Ok(resolved)
}

fn check_target_path(project: &Path, target: &Path) -> io::Result<()> {
    if !target.starts_with(project.join("Config"))
        || target.extension() != Some(OsStr::new("ini"))
        || target.components().any(|part| part == Component::ParentDir)
    {
        return Err(io::Error::other(
            "swap target must be an .ini file under the project's Config directory",
        ));
    }
    Ok(())
}

fn open_target_dir(cwd: &Path, project: &Path, target: &Path) -> io::Result<File> {
    if !project.is_absolute() || !project.starts_with(cwd) {
        return Err(io::Error::other("project is outside the working directory"));
    }
    check_target_path(project, target)?;
    open_parent(cwd, target)
}

fn open_parent(cwd: &Path, path: &Path) -> io::Result<File> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("file has no parent directory"))?;
    record::open_below(cwd, parent, false, false)
}

fn name(path: &Path) -> io::Result<&OsStr> {
    path.file_name()
        .ok_or_else(|| io::Error::other("invalid file name"))
}

fn file_name(path: &Path) -> Result<&OsStr, Refused> {
    name(path).map_err(|err| Refused(err.to_string()))
}

struct Snapshot {
    bytes: Vec<u8>,
    meta: Metadata,
}

impl Snapshot {
    fn sha256(&self) -> String {
        digest(&self.bytes)
    }

    fn mode(&self) -> u32 {
        self.meta.mode() & 0o7777
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn read_config(dir: &File, name: &OsStr) -> io::Result<Snapshot> {
    let file: File = at::openat(dir, name, READ_FLAGS, Mode::empty())
        .map_err(|err| match err {
            Errno::LOOP => io::Error::other("config file is a symbolic link"),
            _ => err.into(),
        })?
        .into();
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("config must be a regular file"));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(io::Error::other("config file exceeds 4 MiB"));
    }
    let mut bytes = Vec::new();
    (&file).take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(io::Error::other("config file exceeds 4 MiB"));
    }
    let after = file.metadata()?;
    if (
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    ) != (
        after.len(),
        after.mtime(),
        after.mtime_nsec(),
        after.ctime(),
        after.ctime_nsec(),
    ) {
        return Err(io::Error::other("config changed while it was being read"));
    }
    Ok(Snapshot { bytes, meta })
}

const CREATE_FLAGS: OFlags = OFlags::RDWR
    .union(OFlags::CREATE)
    .union(OFlags::EXCL)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

impl Config {
    pub(crate) fn check_writable(&self, cwd: &Path, project: &Path) -> Result<(), Refused> {
        let directory = self.target.parent().expect("validated config has a parent");
        let result = (|| {
            let dir = open_target_dir(cwd, project, &self.target)?;
            // Access checks alone cannot tell whether the sandbox allows file creation.
            let probe = format!(".oxidepm-write-{}.tmp", record::nonce()?);
            let _file = create_file(&dir, &probe)?;
            at::unlinkat(&dir, probe.as_str(), at::AtFlags::empty())?;
            Ok::<_, io::Error>(())
        })();
        result.map_err(|error| {
            Refused(format!(
                "cannot write Config directory {}: {error}",
                directory.display()
            ))
        })
    }
}

fn create_file(dir: &File, name: &str) -> io::Result<File> {
    Ok(at::openat(dir, name, CREATE_FLAGS, Mode::RUSR | Mode::WUSR)?.into())
}
