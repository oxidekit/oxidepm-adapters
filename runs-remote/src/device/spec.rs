use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use oxidepm_adapter_proto::text::has_control;
use oxidepm_adapter_runs::skeleton::valid_campaign;
use oxidepm_adapter_runs_kit::confine::{confine, confine_remote, valid_host};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::remote::invalid;

const PROFILE_BYTES: u64 = 8192;
const MAX_FILES: u64 = 50_000;
const MAX_BYTES: u64 = 20 * 1024 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Spec {
    pub name: String,
    profile: String,
    pub host: String,
    pub base: String,
    pub dest: String,
    pub package_dir: String,
    pub launcher: Vec<String>,
    pub display_check: Vec<String>,
    pub display_restart: Option<Vec<String>>,
    #[serde(default = "default_pid_file")]
    pub pid_file: String,
    #[serde(default = "default_log_seconds")]
    pub log_seconds: u64,
    #[serde(default)]
    pub exclude: Vec<String>,
    pub owner: Option<String>,
}

impl Spec {
    pub fn load(cwd: &Path, path: &str) -> io::Result<Self> {
        let path = project_path(cwd, path)?;
        let mut text = String::new();
        open_file(&path)?
            .take(PROFILE_BYTES + 1)
            .read_to_string(&mut text)?;
        if text.len() as u64 > PROFILE_BYTES {
            return Err(invalid("device profile exceeds 8 KiB"));
        }
        let spec: Self = toml::from_str(&text).map_err(|error| invalid(error.message()))?;
        if spec.profile != "batocera" {
            return Err(invalid("device profile must be batocera"));
        }
        if !valid_campaign(&spec.name) {
            return Err(invalid("device name must be a campaign name"));
        }
        if !valid_host(&spec.host) || spec.host.contains([':', '@']) {
            return Err(invalid("device host must be an SSH alias"));
        }
        if has_control(&spec.package_dir, false) {
            return Err(invalid("package_dir contains a control character"));
        }
        spec.destination()?;
        let pid_path = format!("/{}", spec.pid_file);
        confine_remote("/", &pid_path).map_err(invalid)?;
        if spec.pid_file.is_empty() {
            return Err(invalid("pid_file must be relative to dest"));
        }
        if spec.log_seconds > 120 {
            return Err(invalid("log_seconds must be 0 to 120"));
        }
        if spec.exclude.len() > 20
            || spec.exclude.iter().any(|pattern| {
                pattern.is_empty()
                    || pattern.starts_with('/')
                    || pattern.contains("..")
                    || has_control(pattern, false)
            })
        {
            return Err(invalid(
                "exclude needs at most 20 relative patterns without '..' or control characters",
            ));
        }
        if spec
            .owner
            .as_deref()
            .is_some_and(|owner| !valid_owner(owner))
        {
            return Err(invalid("owner must be a user name or user:group"));
        }
        for (key, argv) in [
            ("launcher", &spec.launcher),
            ("display_check", &spec.display_check),
        ]
        .into_iter()
        .chain(
            spec.display_restart
                .iter()
                .map(|argv| ("display_restart", argv)),
        ) {
            if argv
                .first()
                .is_none_or(|program| program.is_empty() || program.starts_with('-'))
                || argv.iter().any(|arg| has_control(arg, false))
            {
                return Err(invalid(format!(
                    "{key} needs a command and arguments without control characters"
                )));
            }
        }
        Ok(spec)
    }

    pub fn destination(&self) -> io::Result<String> {
        if self.dest.is_empty() || self.dest.starts_with('/') {
            return Err(invalid("dest must be relative to base"));
        }
        guard(&self.base, &format!("{}/{}", self.base, self.dest))
    }
}

fn default_pid_file() -> String {
    ".oxidepm/run.pid".into()
}

fn default_log_seconds() -> u64 {
    20
}

fn valid_owner(owner: &str) -> bool {
    fn account(name: &str) -> bool {
        let mut bytes = name.bytes();
        name.len() <= 32
            && bytes
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
            && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
    }
    owner.split_once(':').map_or_else(
        || account(owner),
        |(user, group)| account(user) && account(group),
    )
}

pub(super) fn guard(base: &str, dest: &str) -> io::Result<String> {
    let path = confine_remote(base, dest).map_err(invalid)?;
    if base == "/" || dest == base || Path::new(dest).components().count() < 3 {
        return Err(invalid(
            "destination must be a subdirectory of base at least two levels below /",
        ));
    }
    Ok(path)
}

fn project_path(cwd: &Path, input: &str) -> io::Result<PathBuf> {
    if has_control(input, false) {
        return Err(invalid("project path contains a control character"));
    }
    let path = confine(cwd, input).map_err(invalid)?;
    let mut prefix = cwd.to_path_buf();
    for part in path.strip_prefix(cwd).expect("confined path").components() {
        prefix.push(part);
        if fs::symlink_metadata(&prefix)?.is_symlink() {
            return Err(invalid("project paths must be free of symbolic links"));
        }
    }
    Ok(path)
}

fn open_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected a regular file"));
    }
    Ok(file)
}

#[derive(Serialize, PartialEq)]
pub(super) struct Package {
    pub path: PathBuf,
    pub files: u64,
    pub bytes: u64,
    pub sha256: String,
}

impl Package {
    pub fn read(cwd: &Path, spec: &Spec) -> io::Result<Self> {
        let path = project_path(cwd, &spec.package_dir)?;
        if path.to_str().is_none_or(|name| has_control(name, false)) || !path.is_dir() {
            return Err(invalid("package_dir must name a UTF-8 directory"));
        }
        let mut entries = PackageEntries {
            root: &path,
            pid_file: &spec.pid_file,
            hash: Sha256::new(),
            files: 0,
            bytes: 0,
        };
        entries.walk(&path)?;
        let PackageEntries {
            files, bytes, hash, ..
        } = entries;
        Ok(Self {
            path,
            files,
            bytes,
            sha256: format!("{:x}", hash.finalize()),
        })
    }
}

struct PackageEntries<'a> {
    root: &'a Path,
    pid_file: &'a str,
    hash: Sha256,
    files: u64,
    bytes: u64,
}

impl PackageEntries<'_> {
    fn walk(&mut self, path: &Path) -> io::Result<()> {
        let mut entries = fs::read_dir(path)?
            .map(|entry| {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_file() {
                    self.files += 1;
                    if self.files > MAX_FILES {
                        return Err(invalid("package_dir exceeds 50,000 files"));
                    }
                }
                Ok((entry.file_name(), entry.path()))
            })
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        self.hash_entry(path, &fs::symlink_metadata(path)?);
        for (_, path) in entries {
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                self.walk(&path)?;
            } else if meta.is_file() {
                self.hash_file(&path)?;
            } else {
                return Err(invalid(
                    "package_dir supports regular files and directories without symbolic links",
                ));
            }
        }
        Ok(())
    }

    fn hash_entry(&mut self, path: &Path, meta: &fs::Metadata) {
        let name = path.strip_prefix(self.root).expect("package member");
        let bytes = name.as_os_str().as_encoded_bytes();
        self.hash.update((bytes.len() as u64).to_be_bytes());
        self.hash.update(bytes);
        self.hash.update(meta.mode().to_be_bytes());
        self.hash.update(meta.mtime().to_be_bytes());
        self.hash.update(meta.mtime_nsec().to_be_bytes());
    }

    fn hash_file(&mut self, path: &Path) -> io::Result<()> {
        if path.strip_prefix(self.root).expect("package member") == Path::new(self.pid_file) {
            return Err(invalid(
                "package_dir must leave the pid record to the launcher",
            ));
        }
        let file = open_file(path)?;
        let meta = file.metadata()?;
        let left = MAX_BYTES - self.bytes;
        if meta.len() > left {
            return Err(invalid("package_dir exceeds 20 GiB"));
        }
        self.hash_entry(path, &meta);
        self.hash.update(meta.len().to_be_bytes());
        let mut hash = Sha256::new();
        let size = io::copy(&mut (&file).take(left + 1), &mut hash)?;
        let end = file.metadata()?;
        if size != meta.len()
            || end.len() != size
            || end.mtime() != meta.mtime()
            || end.mtime_nsec() != meta.mtime_nsec()
            || end.mode() != meta.mode()
        {
            return Err(io::Error::other("package file changed while planning"));
        }
        self.bytes += size;
        self.hash.update(hash.finalize());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_unguarded_remote_paths() {
        for (base, dest) in [
            ("base", "/base/game"),
            ("/base", "base/game"),
            ("/base", "/base/../game"),
            ("/base", "/base-other/game"),
            ("/base", "/base"),
            ("/", "/"),
            ("/", "/top"),
            ("/base", "/base/no\n"),
            ("/base", "/base/no\0"),
            ("/base", "/base/no\x1b"),
            ("/base/", "/base/game"),
            ("/base", "/base//game"),
        ] {
            assert!(guard(base, dest).is_err(), "{base:?} {dest:?}");
        }
        assert_eq!(
            guard("/base", "/base/game version").unwrap(),
            "/base/game version"
        );
    }

    #[test]
    fn validates_owner_accounts() {
        for owner in ["user", "_user-12", "user:games", &"a".repeat(32)] {
            assert!(valid_owner(owner));
        }
        for owner in [
            "",
            "1user",
            "User",
            "user:",
            "user:0",
            "user:group:x",
            "-user",
            "user friend",
            &"a".repeat(33),
        ] {
            assert!(!valid_owner(owner), "{owner:?}");
        }
    }
}
