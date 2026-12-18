//! Temporary replacement of a project's packaging configuration.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::panic::{self, AssertUnwindSafe};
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

    fn verify_entry(&self, dir: &File, name: &OsStr) -> io::Result<()> {
        let file: File = at::openat(dir, name, READ_FLAGS, Mode::empty())?.into();
        if !same_version(&self.meta, &file.metadata()?) {
            return Err(io::Error::other("config changed before replacement"));
        }
        Ok(())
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
    if !same_version(&meta, &after) {
        return Err(io::Error::other("config changed while it was being read"));
    }
    Ok(Snapshot { bytes, meta })
}

fn same_version(before: &Metadata, after: &Metadata) -> bool {
    before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.len() == after.len()
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
}

const SWAPS: &str = "unreal/swaps";
const BACKUPS: &str = ".oxidepm/unreal/backup";
const BACKUP_FILE: &str = "original.ini";
const CREATE_FLAGS: OFlags = OFlags::RDWR
    .union(OFlags::CREATE)
    .union(OFlags::EXCL)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failpoint {
    None,
    Backup,
    Journal,
    Replacement,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Stage {
    BackedUp,
    Swapped,
}

#[derive(Debug, Deserialize, Serialize)]
struct Journal {
    schema: u32,
    swap_id: String,
    project_dir: PathBuf,
    target: PathBuf,
    backup: PathBuf,
    original_sha256: String,
    low_sha256: String,
    mode: u32,
    pid: u32,
    pid_start_ticks: u64,
    state: Stage,
    started_ms: i64,
}

impl Journal {
    fn validate(&self, entry: &Entry) -> io::Result<()> {
        if self.schema != 1
            || self.swap_id != entry.id
            || !self.project_dir.is_absolute()
            || self
                .project_dir
                .components()
                .any(|part| part == Component::ParentDir)
            || check_target_path(&self.project_dir, &self.target).is_err()
            || self.backup != backup_path(&self.project_dir, &self.swap_id)
            || !valid_mode(self.mode)
            || !valid_hash(&self.original_sha256)
            || !valid_hash(&self.low_sha256)
            || self.pid == 0
            || self.pid_start_ticks == 0
            || (entry.pending && self.state != Stage::BackedUp)
        {
            return Err(io::Error::other("invalid swap journal"));
        }
        Ok(())
    }
}

fn backup_path(project: &Path, id: &str) -> PathBuf {
    project.join(BACKUPS).join(id).join(BACKUP_FILE)
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[derive(Debug)]
struct Entry {
    id: String,
    pending: bool,
}

impl Entry {
    fn parse(name: &str) -> Option<Self> {
        let (id, ext) = name.rsplit_once('.')?;
        let (time, nonce) = id.strip_prefix("swap-")?.split_once('-')?;
        if !matches!(ext, "pending" | "json")
            || time.parse::<u64>().is_err()
            || !time.bytes().all(|b| b.is_ascii_digit())
            || nonce.len() != 6
            || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        Some(Self {
            id: id.into(),
            pending: ext == "pending",
        })
    }

    fn name(&self) -> String {
        let extension = if self.pending { "pending" } else { "json" };
        format!("{}.{extension}", self.id)
    }

    fn owner_name(&self) -> String {
        format!("{}.owner", self.id)
    }
}

struct Store(File);

impl Store {
    fn open(state: &Path, create: bool) -> io::Result<Self> {
        record::open_below(state, &state.join(SWAPS), create, true).map(Self)
    }

    fn entries(&self) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for item in at::Dir::read_from(&self.0)? {
            let item = item?;
            if let Some(entry) = item.file_name().to_str().ok().and_then(Entry::parse) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    fn read(&self, entry: &Entry) -> io::Result<Journal> {
        let bytes = record::read(&self.0, &entry.name(), true)?;
        let journal: Journal = serde_json::from_slice(&bytes)?;
        journal.validate(entry)?;
        Ok(journal)
    }

    fn hold_owner(&self, entry: &Entry) -> io::Result<File> {
        let owner = create_file(&self.0, &entry.owner_name())?;
        owner.set_permissions(fs::Permissions::from_mode(0o600))?;
        at::flock(&owner, at::FlockOperation::NonBlockingLockExclusive)?;
        owner.sync_all()?;
        Ok(owner)
    }

    fn owner_live(&self, entry: &Entry, journal: &Journal) -> io::Result<bool> {
        match start_ticks(journal.pid) {
            Ok(ticks) => return Ok(ticks == Some(journal.pid_start_ticks)),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {}
            Err(err) => return Err(err),
        }
        // The sandbox restricts other processes' stat files. A lock maintained by
        // the original owner also distinguishes it from any later user of its PID.
        let owner: File = match at::openat(
            &self.0,
            entry.owner_name().as_str(),
            READ_FLAGS,
            Mode::empty(),
        ) {
            Ok(file) => file.into(),
            Err(Errno::NOENT) => return Ok(true),
            Err(err) => return Err(err.into()),
        };
        let meta = owner.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o7777 != 0o600 {
            return Err(io::Error::other("invalid swap owner file"));
        }
        match at::flock(&owner, at::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(false),
            Err(Errno::WOULDBLOCK) => Ok(true),
            Err(err) => Err(err.into()),
        }
    }

    fn remove_owner(&self, entry: &Entry) -> io::Result<()> {
        match at::unlinkat(&self.0, entry.owner_name().as_str(), at::AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

fn start_ticks(pid: u32) -> io::Result<Option<u64>> {
    let stat = match fs::read(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    // The name field can contain spaces, parentheses and non-UTF-8 bytes.
    let close = stat
        .iter()
        .rposition(|&b| b == b')')
        .ok_or_else(|| io::Error::other("invalid process stat"))?;
    let mut fields = stat[close + 1..]
        .split(|b| b.is_ascii_whitespace())
        .filter(|part| !part.is_empty());
    if matches!(fields.next(), Some(b"Z" | b"X")) {
        return Ok(None);
    }
    fields
        .nth(18)
        .and_then(|part| std::str::from_utf8(part).ok()?.parse().ok())
        .map(Some)
        .ok_or_else(|| io::Error::other("cannot read process start ticks"))
}

pub(crate) fn try_project_lock(
    cwd: &Path,
    project: &Path,
    exclusive: bool,
) -> io::Result<Option<File>> {
    let dir = record::open_below(cwd, project, false, false)?;
    let operation = if exclusive {
        at::FlockOperation::NonBlockingLockExclusive
    } else {
        at::FlockOperation::NonBlockingLockShared
    };
    match at::flock(&dir, operation) {
        Ok(()) => Ok(Some(dir)),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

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

    pub(crate) fn recheck(
        &self,
        cwd: &Path,
        project: &Path,
        low: Option<&Path>,
        target: Option<&Path>,
    ) -> Result<(), Refused> {
        let current = Self::validate(
            cwd,
            project,
            low.unwrap_or(&self.low),
            Some(target.unwrap_or(&self.target)),
        )?;
        if current != *self {
            return Err(Refused(
                "the package configuration changed since the run was started".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn verify_original(&self, cwd: &Path, project: &Path) -> Result<(), Refused> {
        let target = (|| {
            let dir = open_target_dir(cwd, project, &self.target)?;
            read_config(&dir, name(&self.target)?)
        })()
        .map_err(|e| {
            Refused(format!(
                "cannot check restored config {}: {e}",
                self.target.display()
            ))
        })?;
        if target.sha256() != self.original_sha256 || target.mode() != self.mode {
            return Err(Refused(format!(
                "cannot confirm the original config at {}",
                self.target.display()
            )));
        }
        Ok(())
    }
}

fn create_file(dir: &File, name: &str) -> io::Result<File> {
    Ok(at::openat(dir, name, CREATE_FLAGS, Mode::RUSR | Mode::WUSR)?.into())
}

fn write_file(mut file: &File, bytes: &[u8], mode: u32) -> io::Result<()> {
    use std::io::Write;

    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.sync_all()
}

fn replace(
    dir: &File,
    name: &OsStr,
    bytes: &[u8],
    mode: u32,
    sha256: &str,
    check_current: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let temp = format!(".oxidepm-config-{}.tmp", record::nonce()?);
    let file = create_file(dir, &temp)?;
    let result = (|| {
        write_file(&file, bytes, mode)?;
        if read_config(dir, OsStr::new(&temp))?.sha256() != sha256 {
            return Err(io::Error::other("temporary config checksum does not match"));
        }
        check_current()?;
        at::renameat(dir, temp.as_str(), dir, name)?;
        dir.sync_all()
    })();
    if result.is_err() {
        let _ = at::unlinkat(dir, temp.as_str(), at::AtFlags::empty());
    }
    result
}

pub(crate) struct Swap<'a> {
    cwd: &'a Path,
    store: Store,
    entry: Entry,
    journal: Journal,
    _owner: Option<File>,
}

#[derive(Debug)]
pub(crate) struct BeginError {
    pub error: Refused,
    pub report: Option<Report>,
}

impl From<Refused> for BeginError {
    fn from(error: Refused) -> Self {
        Self {
            error,
            report: None,
        }
    }
}

impl From<io::Error> for BeginError {
    fn from(error: io::Error) -> Self {
        Refused(format!("prepare config swap: {error}")).into()
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Report {
    pub id: String,
    pub restored: bool,
    pub blocked: bool,
    pub original_sha256: String,
}

impl Report {
    pub(crate) fn record(&mut self, outcome: &RestoreOutcome) {
        self.restored = matches!(outcome, RestoreOutcome::Restored { .. });
        self.blocked = matches!(outcome, RestoreOutcome::Blocked(_));
    }
}

#[derive(Debug)]
pub(crate) enum RestoreOutcome {
    Restored { cleanup_warning: Option<String> },
    Blocked(String),
}

impl RestoreOutcome {
    pub(crate) fn detail(&self) -> Option<&str> {
        match self {
            Self::Restored { cleanup_warning } => cleanup_warning.as_deref(),
            Self::Blocked(detail) => Some(detail),
        }
    }
}

enum InstallError {
    Failed(io::Error),
    SimulatedCrash,
}

impl From<io::Error> for InstallError {
    fn from(error: io::Error) -> Self {
        Self::Failed(error)
    }
}

impl Failpoint {
    fn check(self, point: Self) -> Result<(), InstallError> {
        if self == point {
            return Err(InstallError::SimulatedCrash);
        }
        Ok(())
    }
}

impl<'a> Swap<'a> {
    pub(crate) fn begin(
        cwd: &'a Path,
        project: &Path,
        state_dir: &Path,
        config: &Config,
        failpoint: Failpoint,
    ) -> Result<Self, BeginError> {
        let (original, low) = read_inputs(cwd, project, &config.target, &config.low)?;
        if original.sha256() != config.original_sha256
            || low.sha256() != config.low_sha256
            || original.mode() != config.mode
        {
            return Err(Refused("the package configuration changed before the swap".into()).into());
        }

        let store = Store::open(state_dir, true)?;
        let started_ms = oxidepm_time::Timestamp::now().unix_millis();
        let id = format!("swap-{started_ms}-{}", record::nonce()?);
        let pid = std::process::id();
        let journal = Journal {
            schema: 1,
            swap_id: id.clone(),
            project_dir: project.to_owned(),
            target: config.target.clone(),
            backup: backup_path(project, &id),
            original_sha256: config.original_sha256.clone(),
            low_sha256: config.low_sha256.clone(),
            mode: original.mode(),
            pid,
            pid_start_ticks: start_ticks(pid)?
                .ok_or_else(|| io::Error::other("process disappeared"))?,
            state: Stage::BackedUp,
            started_ms,
        };
        let entry = Entry { id, pending: true };

        // Sync the location and checksum before creating the backup so recovery can find
        // it if the process exits between the backup and the journal publication.
        let owner = store.hold_owner(&entry)?;
        if let Err(error) = record::publish(&store.0, &entry.name(), &journal, 0o600, false) {
            if store
                .read(&entry)
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                let _ = store.remove_owner(&entry);
            }
            return Err(error.into());
        }
        let mut swap = Self {
            cwd,
            store,
            entry,
            journal,
            _owner: Some(owner),
        };
        match swap.install(&original.bytes, &low.bytes, failpoint) {
            Ok(()) => Ok(swap),
            Err(InstallError::Failed(error)) => {
                let outcome = swap.restore();
                let mut report = swap.report();
                report.record(&outcome);
                Err(BeginError {
                    error: Refused(match outcome.detail() {
                        Some(detail) => format!("prepare config swap: {error}\n{detail}"),
                        None => format!("prepare config swap: {error}"),
                    }),
                    report: Some(report),
                })
            }
            Err(InstallError::SimulatedCrash) => {
                Err(Refused("interrupted config swap".into()).into())
            }
        }
    }

    fn install(
        &mut self,
        original: &[u8],
        low: &[u8],
        failpoint: Failpoint,
    ) -> Result<(), InstallError> {
        let journal = &self.journal;
        let root = record::open_below(self.cwd, &journal.project_dir.join(BACKUPS), true, false)?;
        at::mkdirat(&root, self.entry.id.as_str(), Mode::RWXU).map_err(io::Error::from)?;
        root.sync_all()?;
        let backup = open_parent(self.cwd, &journal.backup)?;
        write_file(&create_file(&backup, BACKUP_FILE)?, original, 0o600)?;
        backup.sync_all()?;
        verified_backup(&backup, &journal.original_sha256)?;
        failpoint.check(Failpoint::Backup)?;

        let pending = self.entry.name();
        let entry = Entry {
            id: self.entry.id.clone(),
            pending: false,
        };
        at::renameat_with(
            &self.store.0,
            pending.as_str(),
            &self.store.0,
            entry.name().as_str(),
            at::RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)?;
        self.entry = entry;
        self.store.0.sync_all()?;
        failpoint.check(Failpoint::Journal)?;

        let dir = open_target_dir(self.cwd, &journal.project_dir, &journal.target)?;
        let target = name(&journal.target)?;
        replace(&dir, target, low, journal.mode, &journal.low_sha256, || {
            let current = self.current_target(&dir)?;
            if current.sha256() != journal.original_sha256 || current.mode() != journal.mode {
                return Err(io::Error::other("target changed before the swap"));
            }
            current.verify_entry(&dir, target)
        })?;
        failpoint.check(Failpoint::Replacement)?;
        self.journal.state = Stage::Swapped;
        record::publish(
            &self.store.0,
            &self.entry.name(),
            &self.journal,
            0o600,
            true,
        )?;
        Ok(())
    }

    pub(crate) fn report(&self) -> Report {
        Report {
            id: self.entry.id.clone(),
            restored: false,
            blocked: false,
            original_sha256: self.journal.original_sha256.clone(),
        }
    }

    pub(crate) fn restore(&self) -> RestoreOutcome {
        match self.restore_bytes() {
            Ok(()) => RestoreOutcome::Restored {
                cleanup_warning: self.cleanup().err().map(|error| {
                    self.details(&format!(
                        "config restored; could not finish cleaning up: {error}"
                    ))
                }),
            },
            Err(error) => {
                RestoreOutcome::Blocked(self.details(&format!("config restore blocked: {error}")))
            }
        }
    }

    fn restore_bytes(&self) -> io::Result<()> {
        let journal = &self.journal;
        let dir = open_target_dir(self.cwd, &journal.project_dir, &journal.target)?;
        let target = name(&journal.target)?;
        let check_current = || {
            let current = self.current_target(&dir)?;
            let hash = current.sha256();
            if hash != journal.low_sha256 && hash != journal.original_sha256 {
                return Err(io::Error::other(
                    "target checksum matches neither the original nor the replacement",
                ));
            }
            current.verify_entry(&dir, target)
        };
        check_current()?;

        let original = match open_parent(self.cwd, &journal.backup)
            .and_then(|dir| verified_backup(&dir, &journal.original_sha256))
        {
            Ok(original) => original,
            Err(err) if self.entry.pending && err.kind() == io::ErrorKind::NotFound => {
                let current = read_config(&dir, target)?;
                if current.sha256() == journal.original_sha256 && current.mode() == journal.mode {
                    return Ok(());
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        replace(
            &dir,
            target,
            &original.bytes,
            journal.mode,
            &journal.original_sha256,
            check_current,
        )?;
        let restored = self.current_target(&dir)?;
        if restored.sha256() != journal.original_sha256 || restored.mode() != journal.mode {
            return Err(io::Error::other(
                "restored config checksum or mode does not match",
            ));
        }
        Ok(())
    }

    fn current_target(&self, dir: &File) -> io::Result<Snapshot> {
        let journal = &self.journal;
        let current_dir = open_target_dir(self.cwd, &journal.project_dir, &journal.target)?;
        let original = dir.metadata()?;
        let current = current_dir.metadata()?;
        if (current.dev(), current.ino()) != (original.dev(), original.ino()) {
            return Err(io::Error::other("the target directory changed"));
        }
        read_config(&current_dir, name(&journal.target)?)
    }

    fn cleanup(&self) -> io::Result<()> {
        let journal = &self.journal;
        let dir = match open_parent(self.cwd, &journal.backup) {
            Ok(dir) => Some(dir),
            Err(err) if self.entry.pending && err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        let has_backup = if let Some(dir) = &dir {
            match verified_backup(dir, &journal.original_sha256) {
                Ok(_) => true,
                Err(err) if self.entry.pending && err.kind() == io::ErrorKind::NotFound => false,
                Err(err) => return Err(err),
            }
        } else {
            false
        };
        at::unlinkat(
            &self.store.0,
            self.entry.name().as_str(),
            at::AtFlags::empty(),
        )?;
        self.store.remove_owner(&self.entry)?;
        self.store.0.sync_all()?;
        if let Some(dir) = dir {
            if has_backup {
                verified_backup(&dir, &journal.original_sha256)?;
                at::unlinkat(&dir, BACKUP_FILE, at::AtFlags::empty())?;
                dir.sync_all()?;
            }
            let root =
                record::open_below(self.cwd, &journal.project_dir.join(BACKUPS), false, false)?;
            at::unlinkat(&root, self.entry.id.as_str(), at::AtFlags::REMOVEDIR)?;
            root.sync_all()?;
        }
        Ok(())
    }

    fn details(&self, message: &str) -> String {
        let journal = &self.journal;
        let checksum = |path: &Path| {
            open_parent(self.cwd, path)
                .and_then(|dir| read_config(&dir, name(path)?))
                .map(|file| file.sha256())
                .unwrap_or_else(|err| format!("unavailable ({err})"))
        };
        format!(
            "{message}\ntarget {} (SHA-256 {})\nbackup {} (SHA-256 {}, expected {})",
            journal.target.display(),
            checksum(&journal.target),
            journal.backup.display(),
            checksum(&journal.backup),
            journal.original_sha256,
        )
    }
}

fn verified_backup(dir: &File, hash: &str) -> io::Result<Snapshot> {
    let backup = read_config(dir, OsStr::new(BACKUP_FILE))?;
    if backup.meta.nlink() != 1 || backup.mode() != 0o600 || backup.sha256() != hash {
        return Err(io::Error::other(
            "backup checksum or permissions do not match",
        ));
    }
    Ok(backup)
}

struct SwapGuard<'a> {
    swap: Swap<'a>,
    outcome: &'a mut Option<RestoreOutcome>,
}

impl Drop for SwapGuard<'_> {
    fn drop(&mut self) {
        *self.outcome = Some(self.swap.restore());
    }
}

pub(crate) fn with_guard<T>(
    swap: Swap<'_>,
    action: impl FnOnce() -> T,
) -> (std::thread::Result<T>, RestoreOutcome) {
    let mut outcome = None;
    let guard = SwapGuard {
        swap,
        outcome: &mut outcome,
    };
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        let _guard = guard;
        action()
    }));
    (
        result,
        outcome.expect("the swap guard records the restore outcome"),
    )
}

#[derive(Debug, Serialize)]
pub(crate) struct Recovery {
    id: String,
    status: RecoveryStatus,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RecoveryStatus {
    Live,
    Outside,
    Busy,
    WouldRestore,
    Restored,
    Blocked,
}

impl Recovery {
    pub(crate) fn blocked(&self) -> bool {
        self.status == RecoveryStatus::Blocked
    }
}

fn existing_store(state_dir: &Path) -> io::Result<Option<Store>> {
    match Store::open(state_dir, false) {
        Ok(store) => Ok(Some(store)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) fn recover(state_dir: &Path, cwd: &Path, dry_run: bool) -> io::Result<Vec<Recovery>> {
    recover_with(state_dir, cwd, dry_run, Store::owner_live)
}

fn recover_with(
    state_dir: &Path,
    cwd: &Path,
    dry_run: bool,
    is_live: impl Fn(&Store, &Entry, &Journal) -> io::Result<bool>,
) -> io::Result<Vec<Recovery>> {
    let Some(store) = existing_store(state_dir)? else {
        return Ok(vec![]);
    };
    let mut results = vec![];
    for entry in store.entries()? {
        let id = entry.id.clone();
        let outcome = recover_one(&store, entry, cwd, dry_run, &is_live);
        let (status, message) = match outcome {
            Ok(Some(outcome)) => outcome,
            Ok(None) => continue,
            Err(err) => (
                RecoveryStatus::Blocked,
                format!("cannot recover {id}: {err}"),
            ),
        };
        results.push(Recovery {
            id,
            status,
            message,
        });
    }
    Ok(results)
}

fn recover_one(
    store: &Store,
    entry: Entry,
    cwd: &Path,
    dry_run: bool,
    is_live: impl Fn(&Store, &Entry, &Journal) -> io::Result<bool>,
) -> io::Result<Option<(RecoveryStatus, String)>> {
    let journal = match store.read(&entry) {
        Ok(journal) => journal,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let id = &journal.swap_id;
    let status = if is_live(store, &entry, &journal)? {
        (RecoveryStatus::Live, format!("{id} is still in use"))
    } else if !journal.project_dir.starts_with(cwd) {
        (
            RecoveryStatus::Outside,
            format!(
                "recover needs to run from {}",
                journal.project_dir.display()
            ),
        )
    } else if dry_run {
        (
            RecoveryStatus::WouldRestore,
            format!("would recover {id} for {}", journal.target.display()),
        )
    } else {
        let Some(_lock) = try_project_lock(cwd, &journal.project_dir, true)? else {
            return Ok(Some((
                RecoveryStatus::Busy,
                format!("project is busy; recover {id} later"),
            )));
        };
        let current = match store.read(&entry) {
            Ok(current) => current,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if current.project_dir != journal.project_dir || is_live(store, &entry, &current)? {
            return Ok(None);
        }
        let swap = Swap {
            cwd,
            store: Store(store.0.try_clone()?),
            entry,
            journal: current,
            _owner: None,
        };
        match swap.restore() {
            RestoreOutcome::Restored { cleanup_warning } => {
                let mut message = format!("restored {id} for {}", journal.target.display());
                if let Some(warning) = cleanup_warning {
                    message.push('\n');
                    message.push_str(&warning);
                }
                (RecoveryStatus::Restored, message)
            }
            RestoreOutcome::Blocked(message) => (RecoveryStatus::Blocked, message),
        }
    };
    Ok(Some(status))
}

/// Check under the project lock, including records published since the initial recovery scan.
pub(crate) fn ensure_clear(state_dir: &Path, project: &Path) -> io::Result<()> {
    let Some(store) = existing_store(state_dir)? else {
        return Ok(());
    };
    for entry in store.entries()? {
        match store.read(&entry) {
            Ok(journal) if journal.project_dir == project => {
                return Err(io::Error::other(format!(
                    "config swap {} is unresolved for {}. Run unreal-package recover.",
                    entry.id,
                    project.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: &str = "Config/DefaultEngine.ini";
    const ORIGINAL: &[u8] = b"[Engine]\r\nsetting=original\r\n";
    const LOW: &[u8] = b"[Engine]\nsetting=low\n";

    struct Fixture {
        root: tempfile::TempDir,
        project: PathBuf,
        state: PathBuf,
        config: Config,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let project = root.path().join("project");
            let state = root.path().join("state");
            fs::create_dir_all(project.join("Config")).unwrap();
            fs::create_dir(&state).unwrap();
            fs::write(project.join(TARGET), ORIGINAL).unwrap();
            fs::write(project.join("Low.ini"), LOW).unwrap();
            let config = Config::validate(&project, &project, Path::new("Low.ini"), None).unwrap();
            Self {
                root,
                project,
                state,
                config,
            }
        }

        fn begin(&self, failpoint: Failpoint) -> Result<Swap<'_>, BeginError> {
            Swap::begin(
                &self.project,
                &self.project,
                &self.state,
                &self.config,
                failpoint,
            )
        }

        fn assert_clean(&self) {
            assert_eq!(fs::read(self.project.join(TARGET)).unwrap(), ORIGINAL);
            assert!(self.state.join(SWAPS).read_dir().unwrap().next().is_none());
            assert!(self
                .project
                .join(BACKUPS)
                .read_dir()
                .unwrap()
                .next()
                .is_none());
        }

        fn interrupted(&self, failpoint: Failpoint, expected: &[u8], pending: bool) {
            assert!(self.begin(failpoint).is_err());
            assert_eq!(fs::read(self.project.join(TARGET)).unwrap(), expected);
            let store = Store::open(&self.state, false).unwrap();
            let entries = store.entries().unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].pending, pending);
            let journal = store.read(&entries[0]).unwrap();
            assert_eq!(journal.state, Stage::BackedUp);
            assert_eq!(fs::read(journal.backup).unwrap(), ORIGINAL);
            let reports =
                recover_with(&self.state, self.root.path(), false, |_, _, _| Ok(false)).unwrap();
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].status, RecoveryStatus::Restored, "{reports:?}");
            self.assert_clean();
        }
    }

    #[test]
    fn interruption_after_the_backup_is_recoverable() {
        Fixture::new().interrupted(Failpoint::Backup, ORIGINAL, true);
    }

    #[test]
    fn interruption_after_publishing_the_journal_is_recoverable() {
        Fixture::new().interrupted(Failpoint::Journal, ORIGINAL, false);
    }

    #[test]
    fn interruption_after_replacing_the_config_is_recoverable() {
        Fixture::new().interrupted(Failpoint::Replacement, LOW, false);
    }

    #[test]
    fn a_panic_between_swap_and_phases_restores_the_config() {
        let fixture = Fixture::new();
        let swap = fixture.begin(Failpoint::None).unwrap();
        let (result, outcome) = with_guard(swap, || {
            assert_eq!(fs::read(fixture.project.join(TARGET)).unwrap(), LOW);
            panic!("test phase panic");
        });
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"test phase panic")
        );
        assert!(matches!(
            outcome,
            RestoreOutcome::Restored {
                cleanup_warning: None
            }
        ));
        fixture.assert_clean();
    }
}
