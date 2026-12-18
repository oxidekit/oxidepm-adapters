//! On-disk package state and the completed archive's revision manifest.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use oxidepm_time::{SignedDuration, Timestamp};
use rustix::fs::{self as at, AtFlags, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::flags::PackageFlags;
use crate::gate::FailKind;
use crate::swap;

pub(crate) const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
pub(crate) const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const CREATE_FLAGS: OFlags = OFlags::WRONLY
    .union(OFlags::CREATE)
    .union(OFlags::EXCL)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const STATE_SCHEMA: &str = "unreal-package-state";
pub(crate) const MANIFEST_SCHEMA: &str = "unreal-package";
pub(crate) const VERSION: u32 = 1;
const MAX_RECORD_BYTES: u64 = 1024 * 1024;
pub const MANIFEST: &str = "package-manifest.json";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Name {
    Build,
    Cook,
    Package,
    Validate,
}

impl Name {
    pub const UAT: [Self; 3] = [Self::Build, Self::Cook, Self::Package];
    pub const ALL: [Self; 4] = [Self::Build, Self::Cook, Self::Package, Self::Validate];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Cook => "cook",
            Self::Package => "package",
            Self::Validate => "validate",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Running,
    Done,
    Failed,
    PhaseTimeout,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Phase {
    pub name: Name,
    pub status: Status,
    pub log: Option<String>,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    pub argv: Vec<String>,
    pub exit_code: Option<i32>,
    pub fail_kind: Option<FailKind>,
}

impl Phase {
    pub fn new(name: Name) -> Self {
        Self {
            name,
            status: Status::Pending,
            log: None,
            started_ms: None,
            ended_ms: None,
            argv: vec![],
            exit_code: None,
            fail_kind: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Recipe {
    pub cwd: PathBuf,
    pub project: PathBuf,
    pub engine: PathBuf,
    pub engine_version: Option<String>,
    pub variant: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_config: Option<swap::Config>,
    pub platform: String,
    pub config: String,
    pub commit: String,
    pub dirty: bool,
    pub archive_dir: PathBuf,
    pub flags: PackageFlags,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct State {
    schema: String,
    version: u32,
    pub id: String,
    #[serde(flatten)]
    pub recipe: Recipe,
    pub phases: Vec<Phase>,
    pub created_ms: i64,
    pub next_phase: Option<Name>,
    pub paused: bool,
    pub finished: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap: Option<swap::Report>,
}

impl State {
    pub fn new(id: String, recipe: Recipe, created_ms: i64) -> Self {
        Self {
            schema: STATE_SCHEMA.into(),
            version: VERSION,
            id,
            recipe,
            phases: Name::ALL.into_iter().map(Phase::new).collect(),
            created_ms,
            next_phase: None,
            paused: false,
            finished: false,
            swap: None,
        }
    }

    pub fn phase(&self, name: Name) -> &Phase {
        &self.phases[name as usize]
    }

    pub fn phase_mut(&mut self, name: Name) -> &mut Phase {
        &mut self.phases[name as usize]
    }

    pub fn failed(&self) -> bool {
        self.restore_blocked()
            || self
                .phases
                .iter()
                .any(|phase| phase.status == Status::Failed)
    }

    pub fn restore_blocked(&self) -> bool {
        self.swap.as_ref().is_some_and(|swap| swap.blocked)
    }

    pub fn manifest_path(&self) -> PathBuf {
        self.recipe.archive_dir.join(MANIFEST)
    }

    pub fn write_manifest(&self, dir: &File) -> io::Result<Evidence> {
        #[derive(Serialize)]
        struct ManifestPhase<'a> {
            name: Name,
            argv: &'a [String],
            ended_ms: Option<i64>,
            exit_code: Option<i32>,
        }

        let recipe = &self.recipe;
        let phases: Vec<_> = self
            .phases
            .iter()
            .take(Name::UAT.len())
            .map(|phase| ManifestPhase {
                name: phase.name,
                argv: &phase.argv,
                ended_ms: phase.ended_ms,
                exit_code: phase.exit_code,
            })
            .collect();
        let mut value = serde_json::json!({
            "schema": MANIFEST_SCHEMA,
            "version": VERSION,
            "id": self.id,
            "commit": recipe.commit,
            "project": recipe.project,
            "dirty": recipe.dirty,
            "engine_version": recipe.engine_version,
            "variant": recipe.variant,
            "platform": recipe.platform,
            "config": recipe.config,
            "phases": phases,
            "flags": recipe.flags,
            "created_ms": self.created_ms,
            "ended_ms": self.phase(Name::Package).ended_ms,
        });
        if let Some(config) = &recipe.swap_config {
            value["low_sha256"] = serde_json::json!(config.low_sha256);
            value["original_sha256"] = serde_json::json!(config.original_sha256);
            value["swap_restored"] =
                serde_json::json!(self.swap.as_ref().is_some_and(|swap| swap.restored));
        }
        let bytes = publish(dir, MANIFEST, &value, 0o644, false)?;
        Ok(self.evidence(&bytes))
    }

    pub fn read_evidence(&self, dir: &File) -> io::Result<Option<Evidence>> {
        let bytes = match read(dir, MANIFEST, false) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let value: Value = serde_json::from_slice(&bytes)?;
        if value["schema"] != MANIFEST_SCHEMA
            || value["version"] != VERSION
            || value["id"] != self.id
        {
            return Err(io::Error::other(
                "the archive has an unrelated package manifest",
            ));
        }
        Ok(Some(self.evidence(&bytes)))
    }

    fn evidence(&self, bytes: &[u8]) -> Evidence {
        Evidence {
            kind: "manifest",
            reference: self.manifest_path(),
            checksum: format!("{:x}", Sha256::digest(bytes)),
        }
    }
}

#[derive(Serialize)]
pub struct Evidence {
    kind: &'static str,
    #[serde(rename = "ref")]
    reference: PathBuf,
    checksum: String,
}

pub struct Store(File);

impl Store {
    pub fn open(state: &Path, create: bool) -> io::Result<Self> {
        let dir = open_below(state, &state.join("unreal/packages"), create, true)?;
        Ok(Self(dir))
    }

    pub fn load(&self, id: &str) -> io::Result<State> {
        let bytes = read(&self.0, &format!("{id}.json"), true)?;
        let value: Value = serde_json::from_slice(&bytes)?;
        if value["schema"] != STATE_SCHEMA || value["version"] != VERSION {
            return Err(io::Error::other("unknown package state schema or version"));
        }
        let mut state: State = serde_json::from_value(value)?;
        if state.phases.iter().map(|phase| phase.name).eq(Name::UAT) {
            state.phases.push(Phase::new(Name::Validate));
        }
        if state.id != id || !state.phases.iter().map(|phase| phase.name).eq(Name::ALL) {
            return Err(io::Error::other("invalid package state"));
        }
        Ok(state)
    }

    pub fn save(&self, state: &State, replace: bool) -> io::Result<()> {
        publish(
            &self.0,
            &format!("{}.json", state.id),
            state,
            0o600,
            replace,
        )?;
        Ok(())
    }
}

pub(crate) fn open_read(dir: &File, name: &str, private: bool) -> io::Result<File> {
    let file: File = at::openat(dir, name, READ_FLAGS, Mode::empty())?.into();
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || (private && meta.permissions().mode() & 0o077 != 0) {
        return Err(io::Error::other("invalid package record file"));
    }
    Ok(file)
}

pub(crate) fn read(dir: &File, name: &str, private: bool) -> io::Result<Vec<u8>> {
    let file = open_read(dir, name, private)?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::other("package record is too large"));
    }
    Ok(bytes)
}

/// Publish a complete, synchronized file. The manifest and the first state record use
/// a no-replace rename so readers can only see the full contents and an existing name wins.
pub(crate) fn publish(
    dir: &File,
    name: &str,
    value: &impl Serialize,
    mode: u32,
    replace: bool,
) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::other("package record is too large"));
    }
    publish_file(dir, name, mode, replace, |file| file.write_all(&bytes))?;
    Ok(bytes)
}

pub(crate) fn publish_json_once(dir: &File, name: &str, value: &impl Serialize) -> io::Result<()> {
    let mut expected = serde_json::to_vec_pretty(value)?;
    expected.push(b'\n');
    if expected.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::other("package record is too large"));
    }
    match publish_archive_file(dir, name, |file| file.write_all(&expected)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if read(dir, name, false)? == expected {
                Ok(())
            } else {
                Err(io::Error::other("existing validation report differs"))
            }
        }
        Err(error) => Err(error),
    }
}

/// Keep the archive free of partial output while hashing and writing a report.
pub(crate) fn publish_archive_file(
    dir: &File,
    name: &str,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let flags = OFlags::RDWR | OFlags::TMPFILE | OFlags::CLOEXEC;
    let mut file: File = match at::openat(dir, ".", flags, Mode::RUSR | Mode::WUSR) {
        Ok(file) => file.into(),
        Err(Errno::OPNOTSUPP | Errno::INVAL | Errno::ISDIR | Errno::ACCESS | Errno::PERM) => {
            return publish_file(dir, name, 0o644, false, fill);
        }
        Err(error) => return Err(error.into()),
    };
    fill(&mut file)?;
    file.set_permissions(fs::Permissions::from_mode(0o644))?;
    file.sync_all()?;
    // Following our own proc descriptor links the completed inode without replacing a name.
    let descriptor = format!("/proc/self/fd/{}", file.as_raw_fd());
    match at::linkat(
        at::CWD,
        descriptor.as_str(),
        dir,
        name,
        AtFlags::SYMLINK_FOLLOW,
    ) {
        Ok(()) => dir.sync_all(),
        Err(Errno::ACCESS | Errno::PERM | Errno::NOENT | Errno::OPNOTSUPP | Errno::XDEV) => {
            file.rewind()?;
            publish_file(dir, name, 0o644, false, |output| {
                io::copy(&mut file, output).map(|_| ())
            })
        }
        Err(error) => Err(error.into()),
    }
}

fn publish_file(
    dir: &File,
    name: &str,
    mode: u32,
    replace: bool,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let temp_name = format!(".{name}.{}.tmp", nonce()?);
    let mut file: File = at::openat(
        dir,
        temp_name.as_str(),
        CREATE_FLAGS,
        Mode::RUSR | Mode::WUSR,
    )?
    .into();
    let result = (|| {
        fill(&mut file)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        if replace {
            at::renameat(dir, temp_name.as_str(), dir, name)?;
        } else {
            at::renameat_with(dir, temp_name.as_str(), dir, name, RenameFlags::NOREPLACE)?;
        }
        dir.sync_all()
    })();
    if result.is_err() {
        let _ = at::unlinkat(dir, temp_name.as_str(), AtFlags::empty());
    }
    result
}

pub fn nonce() -> io::Result<String> {
    let mut bytes = [0u8; 3];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2]))
}

fn create_dir(parent: &File, name: &OsStr, mode: Mode) -> io::Result<()> {
    match at::mkdirat(parent, name, mode) {
        Ok(()) => parent.sync_all(),
        Err(Errno::EXIST) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Walk from an already checked base directory without following links on the way.
pub fn open_below(base: &Path, path: &Path, create: bool, private: bool) -> io::Result<File> {
    let relative = path
        .strip_prefix(base)
        .map_err(|_| io::Error::other("directory is outside its base"))?;
    let mut parent: File = at::open(base, DIR_FLAGS, Mode::empty())?.into();
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return Err(io::Error::other("invalid directory component"));
        };
        if create {
            let mode = if private {
                Mode::RWXU
            } else {
                Mode::from_raw_mode(0o755)
            };
            create_dir(&parent, name, mode)?;
        }
        let dir: File = at::openat(&parent, name, DIR_FLAGS, Mode::empty())
            .map_err(|error| match error {
                Errno::NOTDIR | Errno::LOOP => io::Error::other(format!(
                    "directory component {:?} is a symbolic link or is not a directory",
                    name
                )),
                _ => error.into(),
            })?
            .into();
        if private && dir.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "the package state directory must be private",
            ));
        }
        parent = dir;
    }
    Ok(parent)
}

pub fn check_directory(cwd: &Path, path: &Path) -> io::Result<()> {
    match open_below(cwd, path, false, false) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn choose_archive(
    cwd: &Path,
    root: &Path,
    mut time: Timestamp,
    commit: &str,
    suffix: &str,
    dry_run: bool,
) -> io::Result<PathBuf> {
    let part = commit.get(..8).unwrap_or(commit);
    let parent = match open_below(cwd, root, !dry_run, false) {
        Ok(dir) => Some(dir),
        Err(e) if dry_run && e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    loop {
        let name = format!("{}-{part}{suffix}", time.strftime("%Y%m%d-%H%M%S"));
        let Some(dir) = &parent else {
            return Ok(root.join(name));
        };
        if dry_run {
            match at::statat(dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::NOENT) => return Ok(root.join(name)),
                Ok(_) => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            // mkdir reserves the path exclusively, including when calls are concurrent.
            match at::mkdirat(dir, name.as_str(), Mode::from_raw_mode(0o755)) {
                Ok(()) => {
                    dir.sync_all()?;
                    return Ok(root.join(name));
                }
                Err(Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
        }
        time += SignedDuration::from_secs(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_reserved_at_the_same_instant_get_distinct_utc_names() {
        let root = tempfile::tempdir().unwrap();
        let time = Timestamp::parse_rfc3339("2026-12-31T23:59:59Z").unwrap();
        let reserve =
            || choose_archive(root.path(), root.path(), time, "0123456789", "", false).unwrap();
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(reserve);
            let second = reserve();
            (first.join().unwrap(), second)
        });
        let mut paths = [first, second];
        paths.sort();
        assert_eq!(paths[0], root.path().join("20261231-235959-01234567"));
        assert_eq!(paths[1], root.path().join("20270101-000000-01234567"));
        assert!(paths.iter().all(|path| path.is_dir()));
    }

    fn at(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_unix(secs, nanos).unwrap()
    }

    fn millis(time: Timestamp) -> i64 {
        time.unix_millis()
    }

    #[test]
    fn archive_names_and_millis_are_pinned_for_fixed_instants() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        let root = tempfile::tempdir().unwrap();
        for (nanos, want_ms) in [
            (0, 1_796_906_096_000),
            (120_000_000, 1_796_906_096_120),
            (123_400_000, 1_796_906_096_123),
            (123_456_780, 1_796_906_096_123),
            (123_456_789, 1_796_906_096_123),
        ] {
            let instant = at(BASE, nanos);
            let path = choose_archive(
                root.path(),
                root.path(),
                instant,
                "0123456789",
                "-low",
                true,
            )
            .unwrap();
            assert_eq!(
                path,
                root.path().join("20261210-123456-01234567-low"),
                "nanos={nanos}"
            );
            assert_eq!(millis(instant), want_ms, "nanos={nanos}");
        }

        let epoch =
            choose_archive(root.path(), root.path(), at(0, 0), "01234567", "", true).unwrap();
        assert_eq!(epoch, root.path().join("19700101-000000-01234567"));

        let late = choose_archive(
            root.path(),
            root.path(),
            at(4_102_444_799, 500_000_000),
            "01234567",
            "",
            true,
        )
        .unwrap();
        assert_eq!(late, root.path().join("20991231-235959-01234567"));
    }
}
