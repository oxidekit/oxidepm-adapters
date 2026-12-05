use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use oxidepm_adapter_kit::state::StateDir;
use rustix::fs::{openat, openat2, statat, unlinkat, AtFlags, Mode, OFlags, ResolveFlags, CWD};
use sha2::{Digest, Sha256};
use tempfile::{Builder, TempDir};

use super::{Failure, AUDIT_DIR, BAD_DIGEST, BAD_SIZE};

const PREFIX: &str = "repo-bundle-";

pub(super) fn sweep(state: &Path) -> Result<(), Failure> {
    let scratch = state.join("scratch");
    StateDir::open(&scratch)?;
    for entry in fs::read_dir(scratch)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(PREFIX.as_bytes())
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

pub(super) fn scratch(state: &Path) -> Result<TempDir, Failure> {
    let scratch = state.join("scratch");
    StateDir::open(&scratch)?;
    Ok(Builder::new().prefix(PREFIX).tempdir_in(scratch)?)
}

pub(super) struct Destination {
    dir: OwnedFd,
    name: String,
    digest_name: String,
}

impl Destination {
    pub fn open(root: &Path, input: &str, state: &Path, repo: &Path) -> Result<Self, Failure> {
        if !root.is_absolute() || root.canonicalize().ok().as_deref() != Some(root) {
            return Err("handoff directory must be absolute, canonical and accessible".into());
        }
        let supplied = Path::new(input);
        let relative = if supplied.is_absolute() {
            supplied
                .strip_prefix(root)
                .map_err(|_| "bundle path is outside the handoff directory")?
        } else {
            supplied
        };
        if !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err("bundle path must stay inside the handoff directory".into());
        }
        let name = relative
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|name| name.len() <= 248 && !name.chars().any(char::is_control))
            .ok_or("bundle needs a file name of at most 248 bytes without control characters")?;
        let target = root.join(relative);
        if target.starts_with(state.join("scratch"))
            || target.starts_with(state.join(AUDIT_DIR))
            || target.starts_with(repo)
        {
            return Err(
                "bundle files must be outside the scratch and audit directories and repository"
                    .into(),
            );
        }

        let dir = openat2(
            CWD,
            target.parent().expect("handoff path is absolute"),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )
        .map_err(|e| format!("cannot open handoff directory: {e}"))?;
        let dir_file = File::from(dir);
        if dir_file.metadata()?.mode() & 0o022 != 0 {
            return Err("handoff directory must be writable only by its owner".into());
        }
        Ok(Self {
            dir: dir_file.into(),
            name: name.into(),
            digest_name: format!("{name}.sha256"),
        })
    }

    pub fn require_absent(&self) -> Result<(), Failure> {
        for name in [&self.name, &self.digest_name] {
            match statat(&self.dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Err(rustix::io::Errno::NOENT) => (),
                Err(e) => return Err(format!("cannot inspect handoff file: {e}").into()),
                Ok(_) => return Err("bundle or its digest already exists".into()),
            }
        }
        Ok(())
    }

    pub fn publish(&self, path: &Path, maximum: u64) -> Result<u64, Failure> {
        let source = File::open(path)?;
        let size = source.metadata()?.len();
        if size > maximum {
            return Err(oversize());
        }
        let mut bundle = self.new_file(&self.name)?;
        let written = (|| {
            let (size, digest) = copy_hashed(source, &mut bundle, maximum)?;
            bundle.sync_all()?;
            let mut sidecar = self.new_file(&self.digest_name)?;
            let saved =
                writeln!(sidecar, "{digest}  {}", self.name).and_then(|()| sidecar.sync_all());
            if saved.is_err() {
                let _ = unlinkat(&self.dir, self.digest_name.as_str(), AtFlags::empty());
            }
            saved?;
            Ok(size)
        })();
        if written.is_err() {
            let _ = unlinkat(&self.dir, self.name.as_str(), AtFlags::empty());
        }
        written
    }

    pub fn snapshot(&self, path: &Path, maximum: u64) -> Result<(), Failure> {
        let source = self.read_file(&self.name)?;
        if source.metadata()?.len() > maximum {
            return Err(oversize());
        }
        let mut snapshot = File::create_new(path)?;
        let (_, actual) = copy_hashed(source, &mut snapshot, maximum)?;
        let expected = self
            .expected_digest()
            .map_err(|_| Failure::new(BAD_DIGEST, "missing or malformed SHA-256 sidecar"))?;
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(Failure::new(
                BAD_DIGEST,
                "bundle does not match its SHA-256 sidecar",
            ));
        }
        Ok(())
    }

    fn expected_digest(&self) -> Result<String, Failure> {
        let mut contents = String::new();
        self.read_file(&self.digest_name)?
            .take(512)
            .read_to_string(&mut contents)?;
        let suffix = format!("  {}\n", self.name);
        let digest = contents
            .strip_suffix(&suffix)
            .ok_or("invalid digest line")?;
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid SHA-256 digest".into());
        }
        Ok(digest.into())
    }

    fn read_file(&self, name: &str) -> Result<File, Failure> {
        let fd = openat(
            &self.dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| format!("cannot open handoff file: {e}"))?;
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err("handoff files must be regular files".into());
        }
        Ok(file)
    }

    fn new_file(&self, name: &str) -> Result<File, Failure> {
        let fd = openat(
            &self.dir,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|e| format!("cannot create handoff file: {e}"))?;
        Ok(File::from(fd))
    }
}

fn copy_hashed(
    mut source: File,
    target: &mut File,
    maximum: u64,
) -> Result<(u64, String), Failure> {
    let mut digest = Sha256::new();
    let mut size = 0;
    let mut buf = [0; 64 * 1024];
    loop {
        let n = source.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > maximum {
            return Err(oversize());
        }
        digest.update(&buf[..n]);
        target.write_all(&buf[..n])?;
    }
    Ok((size, format!("{:x}", digest.finalize())))
}

pub(super) fn oversize() -> Failure {
    Failure::new(BAD_SIZE, "bundle exceeds the byte limit")
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        format!("handoff file or scratch directory: {error}").into()
    }
}
