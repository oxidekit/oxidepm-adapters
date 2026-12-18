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
        if matches_excluded(&target, state, Some("scratch"))
            || matches_excluded(&target, state, Some(AUDIT_DIR))
            || matches_excluded(&target, repo, None)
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

fn matches_excluded(target: &Path, base: &Path, sub: Option<&str>) -> bool {
    let raw = match sub {
        Some(child) => base.join(child),
        None => base.to_path_buf(),
    };
    if target.starts_with(&raw) {
        return true;
    }
    if let Ok(canon_raw) = raw.canonicalize() {
        if target.starts_with(&canon_raw) {
            return true;
        }
    }
    if let Ok(canon_base) = base.canonicalize() {
        let via_canon_base = match sub {
            Some(child) => canon_base.join(child),
            None => canon_base,
        };
        if target.starts_with(&via_canon_base) {
            return true;
        }
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn destination_excludes_canonical_state_and_repo_paths() {
        let dir = tempfile::tempdir().unwrap();
        let real_state = dir.path().join("real-state");
        let real_repo = dir.path().join("real-repo");
        fs::create_dir_all(real_state.join("scratch")).unwrap();
        fs::create_dir_all(real_state.join(AUDIT_DIR)).unwrap();
        fs::create_dir_all(&real_repo).unwrap();
        for p in [
            &real_state,
            &real_state.join("scratch"),
            &real_state.join(AUDIT_DIR),
            &real_repo,
        ] {
            fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let state_link = dir.path().join("state-link");
        let repo_link = dir.path().join("repo-link");
        symlink(&real_state, &state_link).unwrap();
        symlink(&real_repo, &repo_link).unwrap();

        let scratch_canon = real_state.join("scratch").canonicalize().unwrap();
        let audit_canon = real_state.join(AUDIT_DIR).canonicalize().unwrap();
        let repo_canon = real_repo.canonicalize().unwrap();

        for forbidden_root in [&scratch_canon, &audit_canon, &repo_canon] {
            assert!(
                Destination::open(forbidden_root, "out.bundle", &state_link, &repo_link).is_err(),
                "must refuse handoff inside {}",
                forbidden_root.display()
            );
        }

        // Also check when `scratch` does not exist yet under a symlinked state directory.
        let uncreated_state = dir.path().join("empty-state");
        fs::create_dir(&uncreated_state).unwrap();
        fs::set_permissions(&uncreated_state, fs::Permissions::from_mode(0o700)).unwrap();
        let uncreated_link = dir.path().join("empty-state-link");
        symlink(&uncreated_state, &uncreated_link).unwrap();
        let handoff_parent = uncreated_state.canonicalize().unwrap();
        assert!(
            Destination::open(
                &handoff_parent,
                "scratch/out.bundle",
                &uncreated_link,
                &repo_link,
            )
            .is_err(),
            "must refuse uncreated scratch subdir under symlinked state dir"
        );
    }
}
