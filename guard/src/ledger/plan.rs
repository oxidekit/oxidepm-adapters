//! Read-only cleanup planning and storage for cleanup candidates.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use oxidepm_time::Timestamp;
use rustix::fs::{
    fchmod, flock, fstat, fsync, mkdirat, open, openat2, renameat_with, statat, statx, unlinkat,
    AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, RenameFlags, ResolveFlags, Stat,
    StatxAttributes, StatxFlags,
};
use rustix::io::{retry_on_intr, Errno};
use rustix::rand::{getrandom, GetRandomFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::cache::{path_sequences, path_value};
use super::lane_states::{LaneState, LaneStates};
use super::protect::{FileId, Protection};
use super::Report;
use crate::config::{valid_path, ConfigError, LedgerConfig};

const SAFE_RESOLVE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_MAGICLINKS);
const DIRECTORY: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);
const PRIVATE_DIR: Mode = PRIVATE_FILE.union(Mode::XUSR);
const RETAINED_PLANS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanState {
    Finished,
    Merged,
    Superseded,
    Orphan,
}

impl CleanState {
    pub(super) fn current(lane: &str, orphan: bool, states: &LaneStates) -> Option<Self> {
        if orphan {
            return Some(Self::Orphan);
        }
        match states.lanes.get(lane)?.state {
            LaneState::Active => None,
            LaneState::Finished => Some(Self::Finished),
            LaneState::Merged => Some(Self::Merged),
            LaneState::Superseded => Some(Self::Superseded),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CleanConfig {
    #[serde(with = "path_sequences")]
    pub allowed_parents: BTreeSet<PathBuf>,
    pub min_age_days: u32,
    pub allowed_states: BTreeSet<CleanState>,
}

impl Default for CleanConfig {
    fn default() -> Self {
        Self {
            allowed_parents: BTreeSet::new(),
            min_age_days: 7,
            allowed_states: BTreeSet::from([CleanState::Merged, CleanState::Superseded]),
        }
    }
}

impl CleanConfig {
    pub(crate) fn validate_homes(&self, owner_homes: &[PathBuf]) -> Result<(), ConfigError> {
        let invalid = |detail| ConfigError::new("E_GUARD_CONFIG_CLEAN", detail);
        if self.allowed_parents.is_empty() {
            return Err(invalid(
                "ledger.clean.allowed_parents needs at least one directory".to_owned(),
            ));
        }
        if owner_homes.is_empty()
            || owner_homes
                .iter()
                .any(|home| !valid_path(home) || home.parent().is_none())
        {
            return Err(invalid(
                "could not identify the owner's home directory".to_owned(),
            ));
        }
        let home_ids: Vec<_> = owner_homes
            .iter()
            .filter_map(|home| fs::metadata(home).ok().map(|stat| (stat.dev(), stat.ino())))
            .collect();
        for parent in &self.allowed_parents {
            let depth = parent
                .components()
                .filter(|part| matches!(part, Component::Normal(_)))
                .count();
            let parent_id = fs::metadata(parent)
                .ok()
                .map(|stat| (stat.dev(), stat.ino()));
            if !valid_path(parent)
                || depth < 3
                || owner_homes.iter().any(|home| parent == home)
                || parent_id.is_some_and(|id| home_ids.contains(&id))
            {
                return Err(invalid(format!(
                    "cleanup parent {parent:?} must be an absolute directory at least three components deep and must exclude the owner's home directory itself"
                )));
            }
        }
        Ok(())
    }

    /// Read and validate the configured cleanup policy.
    pub fn for_ledger<'a>(
        ledger: &'a LedgerConfig,
        owner_home: &Path,
    ) -> Result<&'a Self, ConfigError> {
        Self::for_ledger_homes(ledger, &[owner_home.to_path_buf()])
    }

    /// Read and validate the configured cleanup policy against all protected home roots.
    pub fn for_ledger_homes<'a>(
        ledger: &'a LedgerConfig,
        owner_homes: &[PathBuf],
    ) -> Result<&'a Self, ConfigError> {
        let policy = ledger.clean.as_ref().ok_or_else(|| {
            ConfigError::new(
                "E_GUARD_CONFIG_CLEAN",
                "ledger.clean.allowed_parents is required",
            )
        })?;
        policy.validate_homes(owner_homes)?;
        Ok(policy)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub plan_id: String,
    pub created_at: Timestamp,
    pub policy: CleanConfig,
    pub items: Vec<PlanItem>,
    pub total_expected_bytes: u64,
    pub skipped: Vec<SkippedLane>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanItem {
    pub lane: String,
    pub state: CleanState,
    #[serde(with = "path_value")]
    pub parent: PathBuf,
    #[serde(with = "path_value")]
    pub name: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub expected_bytes: u64,
    pub protected_names_seen: bool,
}

impl PlanItem {
    pub fn path(&self) -> PathBuf {
        self.parent.join(&self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkippedLane {
    pub lane: String,
    pub reason: String,
}

impl Plan {
    /// Build a plan from completed ledger rows without writing to the filesystem.
    pub fn build(
        report: &Report,
        states: &LaneStates,
        ledger: &LedgerConfig,
        protection: &Protection,
        owner_home: &Path,
        now: Timestamp,
    ) -> Result<Self, ConfigError> {
        Self::build_with_homes(
            report,
            states,
            ledger,
            protection,
            &[owner_home.to_path_buf()],
            now,
        )
    }

    /// Build a plan protecting all resolved owner and OxidePM home directories.
    pub fn build_with_homes(
        report: &Report,
        states: &LaneStates,
        ledger: &LedgerConfig,
        protection: &Protection,
        owner_homes: &[PathBuf],
        now: Timestamp,
    ) -> Result<Self, ConfigError> {
        let policy = CleanConfig::for_ledger_homes(ledger, owner_homes)?;
        let mut plan = Self {
            plan_id: new_id()
                .map_err(|error| ConfigError::new("E_GUARD_CLEAN_PLAN", error.to_string()))?,
            created_at: now,
            policy: policy.clone(),
            items: Vec::new(),
            total_expected_bytes: 0,
            skipped: Vec::new(),
            job_id: None,
        };
        for row in report.reclaim_rows(states, ledger, now) {
            let candidate = (|| {
                if row.reason != "eligible" {
                    return Err(row.reason.to_owned());
                }
                let lane = &report.lanes[row.lane];
                let state = CleanState::current(row.lane, lane.orphan, states)
                    .filter(|state| policy.allowed_states.contains(state))
                    .ok_or("lane state is outside the cleanup policy")?;
                if row
                    .age_days
                    .is_none_or(|age| age < i64::from(policy.min_age_days))
                {
                    return Err("lane is too recent for the cleanup policy".to_owned());
                }
                let [root] = lane.roots.as_slice() else {
                    return Err("cleanup requires exactly one root per lane".to_owned());
                };
                let root: PathBuf = root.components().collect();
                let (parent, name) = root
                    .parent()
                    .zip(root.file_name())
                    .filter(|(parent, _)| policy.allowed_parents.contains(*parent))
                    .ok_or("lane root is outside the allowed parents")?;
                if owner_homes.iter().any(|home| contains_home(&root, home))
                    || protection.check(&root).is_some()
                    || protection.has_descendant(&root)
                {
                    return Err("protected".to_owned());
                }
                let parent_fd =
                    open_absolute(parent, OFlags::PATH).map_err(|error| error.to_string())?;
                let (_, stat) = open_item(&parent_fd, Path::new(name), None)
                    .map_err(|error| error.to_string())?;
                Ok(PlanItem {
                    lane: row.lane.to_owned(),
                    state,
                    parent: parent.to_owned(),
                    name: PathBuf::from(name),
                    dev: stat.st_dev,
                    ino: stat.st_ino,
                    expected_bytes: row.reclaimable_bytes,
                    protected_names_seen: false,
                })
            })();
            match candidate {
                Ok(item) => {
                    plan.total_expected_bytes = plan
                        .total_expected_bytes
                        .saturating_add(item.expected_bytes);
                    plan.items.push(item);
                }
                Err(reason) => plan.skipped.push(SkippedLane {
                    lane: row.lane.to_owned(),
                    reason,
                }),
            }
        }
        plan.items.sort_by(|a, b| {
            b.expected_bytes
                .cmp(&a.expected_bytes)
                .then_with(|| a.lane.cmp(&b.lane))
        });
        plan.skipped.sort_by(|a, b| a.lane.cmp(&b.lane));
        Ok(plan)
    }

    /// Hash compact JSON with a fixed field order. Identifiers and creation time are metadata.
    pub fn digest(&self) -> String {
        #[derive(Serialize)]
        struct Content<'a> {
            policy: &'a CleanConfig,
            items: &'a [PlanItem],
            total_expected_bytes: u64,
            skipped: &'a [SkippedLane],
        }
        let bytes = serde_json::to_vec(&Content {
            policy: &self.policy,
            items: &self.items,
            total_expected_bytes: self.total_expected_bytes,
            skipped: &self.skipped,
        })
        .expect("plan content is representable as JSON");
        format!("{:x}", Sha256::digest(bytes))
    }

    /// Atomically save a plan in a private directory and retain the five newest plans.
    pub fn save(&self, state_dir: &Path) -> io::Result<()> {
        let name = plan_filename(&self.plan_id)?;
        let dir = open_plans(state_dir, true)?;
        retry_on_intr(|| flock(&dir, FlockOperation::LockExclusive))?;
        match self.write_plan(&dir, &name, RenameFlags::NOREPLACE) {
            Ok(()) => {}
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && read_plan(&dir, &self.plan_id)? == *self => {}
            Err(error) => return Err(error),
        }
        rotate(&dir, &name)?;
        fsync(&dir)?;
        Ok(())
    }

    /// Record the one job allowed to execute the saved plan, before any deletion.
    pub fn mark_started(&self, state_dir: &Path) -> io::Result<String> {
        let name = plan_filename(&self.plan_id)?;
        let dir = open_plans(state_dir, false)?;
        retry_on_intr(|| flock(&dir, FlockOperation::LockExclusive))?;
        if self.job_id.is_some() || read_plan(&dir, &self.plan_id)? != *self {
            return Err(io::Error::other(
                "cleanup plan changed or already has a job",
            ));
        }
        let mut started = self.clone();
        let job_id = new_id()?;
        started.job_id = Some(job_id.clone());
        started.write_plan(&dir, &name, RenameFlags::empty())?;
        fsync(&dir)?;
        Ok(job_id)
    }

    fn write_plan(&self, dir: &OwnedFd, name: &str, flags: RenameFlags) -> io::Result<()> {
        let temporary = format!(".{}.tmp", new_id()?);
        let fd = openat2(
            dir,
            &temporary,
            OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL,
            PRIVATE_FILE,
            SAFE_RESOLVE | ResolveFlags::NO_XDEV,
        )?;
        let write: io::Result<()> = (|| {
            fchmod(&fd, PRIVATE_FILE)?;
            let mut file = File::from(fd);
            serde_json::to_writer(&mut file, self)?;
            file.set_modified(self.created_at.into())?;
            file.sync_all()?;
            renameat_with(dir, &temporary, dir, name, flags)?;
            Ok(())
        })();
        if write.is_err() {
            let _ = unlinkat(dir, &temporary, AtFlags::empty());
        }
        write
    }

    /// Read a plan by its identifier from the private plan directory.
    pub fn load(state_dir: &Path, plan_id: &str) -> io::Result<Self> {
        let dir = open_plans(state_dir, false)?;
        read_plan(&dir, plan_id)
    }
}

fn new_id() -> io::Result<String> {
    let mut bytes = [0; 16];
    if retry_on_intr(|| getrandom(&mut bytes, GetRandomFlags::empty()))? != bytes.len() {
        return Err(io::Error::other(
            "could not get random bytes for a cleanup plan",
        ));
    }
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn plan_filename(id: &str) -> io::Result<String> {
    if id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Ok(format!("{id}.json"))
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid cleanup plan identifier",
        ))
    }
}

fn open_plans(state_dir: &Path, create: bool) -> io::Result<OwnedFd> {
    let state = open_absolute(state_dir, OFlags::PATH)?;
    if create {
        match mkdirat(&state, "plans", PRIVATE_DIR) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let dir = open_directory(&state, Path::new("plans"), OFlags::RDONLY)?;
    let stat = fstat(&dir)?;
    if stat.st_uid != fstat(&state)?.st_uid || stat.st_mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cleanup plans need a private state directory",
        ));
    }
    Ok(dir)
}

fn read_plan(dir: &OwnedFd, id: &str) -> io::Result<Plan> {
    let name = plan_filename(id)?;
    let fd = openat2(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
        SAFE_RESOLVE | ResolveFlags::NO_XDEV,
    )?;
    let stat = fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != fstat(dir)?.st_uid
        || stat.st_mode & 0o777 != 0o600
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cleanup plan must be an owner-only regular file",
        ));
    }
    let plan: Plan = serde_json::from_reader(BufReader::new(File::from(fd)))?;
    if plan.plan_id != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cleanup plan identifier does not match its file",
        ));
    }
    Ok(plan)
}

fn rotate(dir: &OwnedFd, current: &str) -> io::Result<()> {
    let mut retained = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        let Some(id) = name
            .strip_suffix(".json")
            .filter(|id| plan_filename(id).is_ok())
        else {
            continue;
        };
        let stat = statat(dir, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile {
            retained.push((
                stat.st_mtime,
                stat.st_mtime_nsec,
                name == current,
                id.to_owned(),
            ));
        }
    }
    retained.sort_unstable_by(|a, b| b.cmp(a));
    for (_, _, _, id) in retained.iter().skip(RETAINED_PLANS) {
        unlinkat(dir, plan_filename(id)?, AtFlags::empty())?;
    }
    Ok(())
}

pub(super) fn contains_home(path: &Path, owner_home: &Path) -> bool {
    owner_home.starts_with(path)
        || fs::canonicalize(owner_home).is_ok_and(|home| home.starts_with(path))
}

pub(super) fn identity(stat: &Stat) -> FileId {
    (stat.st_dev, stat.st_ino)
}

pub(super) fn open_absolute(path: &Path, access: OFlags) -> rustix::io::Result<OwnedFd> {
    let relative = path.strip_prefix("/").map_err(|_| Errno::INVAL)?;
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(Errno::INVAL);
    }
    let root = open("/", DIRECTORY | OFlags::PATH, Mode::empty())?;
    let relative = if relative.as_os_str().is_empty() {
        Path::new(".")
    } else {
        relative
    };
    openat2(
        &root,
        relative,
        access | DIRECTORY,
        Mode::empty(),
        SAFE_RESOLVE,
    )
}

pub(super) fn open_directory(
    parent: impl AsFd,
    path: &Path,
    access: OFlags,
) -> rustix::io::Result<OwnedFd> {
    openat2(
        parent,
        path,
        access | DIRECTORY,
        Mode::empty(),
        SAFE_RESOLVE | ResolveFlags::NO_XDEV,
    )
}

pub(super) fn open_entry(parent: impl AsFd, name: &Path) -> rustix::io::Result<OwnedFd> {
    openat2(
        parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        SAFE_RESOLVE | ResolveFlags::NO_XDEV,
    )
}

pub(super) fn is_entry_name(name: &Path) -> bool {
    matches!(name.components().next(), Some(Component::Normal(part)) if part.as_bytes() == name.as_os_str().as_bytes())
}

pub(super) fn open_item(
    parent: &OwnedFd,
    name: &Path,
    expected: Option<FileId>,
) -> rustix::io::Result<(OwnedFd, Stat)> {
    if !is_entry_name(name) {
        return Err(Errno::INVAL);
    }
    let seen = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(seen.st_mode) != FileType::Directory {
        return Err(Errno::NOTDIR);
    }
    if expected.is_some_and(|id| identity(&seen) != id) {
        return Err(Errno::STALE);
    }
    if fstat(parent)?.st_dev != seen.st_dev {
        return Err(Errno::XDEV);
    }
    let fd = open_directory(parent, name, OFlags::RDONLY)?;
    let opened = fstat(&fd)?;
    if identity(&opened) != identity(&seen) {
        return Err(Errno::STALE);
    }
    if mount_root(&fd)? {
        return Err(Errno::XDEV);
    }
    Ok((fd, opened))
}

pub(super) fn mount_root(dir: &OwnedFd) -> rustix::io::Result<bool> {
    let stat = statx(dir, "", AtFlags::EMPTY_PATH, StatxFlags::TYPE)?;
    if !stat
        .stx_attributes_mask
        .contains(StatxAttributes::MOUNT_ROOT)
    {
        return Err(Errno::NOTSUP);
    }
    Ok(stat.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))
}
