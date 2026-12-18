//! Apply a cleanup plan using directory descriptors and a fresh view of the cleanup policy.

use std::collections::BTreeSet;
use std::ffi::{CStr, OsStr};
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use oxidepm_time::Timestamp;
use rustix::fs::{fstat, fstatfs, statat, unlinkat, AtFlags, Dir, FileType, OFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::cache::path_value;
use super::clean_audit::Audit;
use super::lane_states::LaneStates;
use super::plan::{
    contains_home, identity, is_entry_name, mount_root, open_absolute, open_directory, open_entry,
    open_item, CleanConfig, CleanState, Plan, PlanItem,
};
use super::protect::{FileId, Protection};
use crate::config::Config;

/// Observes or interrupts an in-flight cleanup.
pub trait Hooks {
    fn before_item(&self, _path: &Path) {}

    fn cancelled(&self) -> bool {
        false
    }
}

impl Hooks for () {}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CleanReport {
    /// A plan-wide refusal ends execution immediately.
    pub refused: Option<String>,
    pub items: Vec<ItemReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_error: Option<String>,
}

impl CleanReport {
    fn for_plan(plan: &Plan) -> Self {
        Self {
            items: plan.items.iter().map(ItemReport::new).collect(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    NotAttempted,
    Removed,
    Incomplete,
    Refused,
    #[serde(rename = "not permitted by the grant")]
    NotPermittedByGrant,
    ParentBlocked,
    #[serde(rename = "stopped: protected content")]
    StoppedProtected,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ItemReport {
    pub lane: String,
    #[serde(with = "path_value")]
    pub path: PathBuf,
    pub outcome: Outcome,
    pub expected_bytes: u64,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
    pub freed_bytes: Option<u64>,
    pub reclaimed_less_than_expected: bool,
    pub failures: Vec<EntryFailure>,
    #[serde(with = "super::cache::path_sequences")]
    pub skipped_mounts: Vec<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EntryFailure {
    #[serde(with = "path_value")]
    pub path: PathBuf,
    pub error: String,
}

impl ItemReport {
    fn new(item: &PlanItem) -> Self {
        Self {
            lane: item.lane.clone(),
            path: item.path(),
            outcome: Outcome::NotAttempted,
            expected_bytes: item.expected_bytes,
            free_before: None,
            free_after: None,
            freed_bytes: None,
            reclaimed_less_than_expected: false,
            failures: Vec::new(),
            skipped_mounts: Vec::new(),
        }
    }

    fn stop(&mut self, problem: Problem, otherwise: Outcome) {
        self.outcome = match &problem {
            Problem::Protected(_) => Outcome::StoppedProtected,
            Problem::Filesystem(_, error) if permission_denied(*error) => {
                Outcome::NotPermittedByGrant
            }
            _ => otherwise,
        };
        let (path, error) = problem.describe();
        self.failures.push(EntryFailure { path, error });
    }

    fn measure_after(&mut self, parent: &OwnedFd) {
        match free_bytes(parent) {
            Ok(after) => {
                self.free_after = Some(after);
                if let Some(before) = self.free_before {
                    let freed = after.saturating_sub(before);
                    self.freed_bytes = Some(freed);
                    self.reclaimed_less_than_expected = freed < self.expected_bytes.div_ceil(2);
                }
            }
            Err(error) => self.failures.push(EntryFailure {
                path: self.path.clone(),
                error: format!("could not measure free space after cleanup: {error}"),
            }),
        }
    }
}

/// The paths needed to reload the current configuration and lane states during cleanup.
pub struct Cleaner<'a> {
    state_dir: &'a Path,
    owner_homes: Vec<PathBuf>,
}

impl<'a> Cleaner<'a> {
    pub fn new(state_dir: &'a Path, owner_home: &'a Path) -> Self {
        Self {
            state_dir,
            owner_homes: vec![owner_home.to_path_buf()],
        }
    }

    pub fn with_homes(state_dir: &'a Path, owner_homes: Vec<PathBuf>) -> Self {
        Self {
            state_dir,
            owner_homes,
        }
    }

    /// Inspect every item before deleting anything. Open and check each item again just
    /// before removal. The caller is responsible for authorizing the exact plan digest.
    pub fn execute(&self, plan: &Plan, protection: &Protection, hooks: &impl Hooks) -> CleanReport {
        let mut report = CleanReport::for_plan(plan);
        self.execute_items(plan, protection, hooks, &mut report, &mut |_| Ok(()));
        report
    }

    /// Record each item's outcome before moving on to the next.
    /// The caller must authorize the plan and hold the state directory's writer lock.
    pub fn execute_audited(
        &self,
        plan: &Plan,
        protection: &Protection,
        hooks: &impl Hooks,
        mut progress: impl FnMut(usize),
    ) -> CleanReport {
        let mut report = CleanReport::for_plan(plan);
        let mut audit = match Audit::open(self.state_dir, &plan.plan_id) {
            Ok(audit) => audit,
            Err(error) => {
                report.audit_error = Some(error.to_string());
                return report;
            }
        };
        let mut recorded = 0;
        let mut record = |item: &ItemReport| {
            audit.append(item)?;
            recorded += 1;
            progress(recorded);
            Ok(())
        };
        self.execute_items(plan, protection, hooks, &mut report, &mut record);
        if report.audit_error.is_none() {
            for item in &report.items[recorded..] {
                match audit.append(item) {
                    Ok(()) => {
                        recorded += 1;
                        progress(recorded);
                    }
                    Err(error) => {
                        report.audit_error = Some(error.to_string());
                        break;
                    }
                }
            }
        }
        report
    }

    fn execute_items(
        &self,
        plan: &Plan,
        protection: &Protection,
        hooks: &impl Hooks,
        report: &mut CleanReport,
        record: &mut impl FnMut(&ItemReport) -> io::Result<()>,
    ) {
        let prepare = || {
            self.validate_plan(plan)?;
            Snapshot::load(self, protection)
        };
        let initial = match prepare() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                report.refused = Some(error);
                return;
            }
        };
        let mut prepared = Vec::with_capacity(plan.items.len());
        let mut blocked = BTreeSet::new();
        for (item, result) in plan.items.iter().zip(&mut report.items) {
            if hooks.cancelled() {
                report.refused = Some("cleanup was interrupted".into());
                return;
            }
            let rules = match initial.rules(item, &plan.policy) {
                Ok(rules) => rules,
                Err(error) => {
                    report.refused = Some(error);
                    return;
                }
            };
            let inspected = OpenItem::open(item, None, &rules).and_then(|opened| {
                let parent_id = opened.parent_id;
                opened.walk(item, &rules, result, WalkMode::Inspect, hooks)?;
                Ok(parent_id)
            });
            let parent_id = match inspected {
                Ok(id) => Some(id),
                Err(
                    problem
                    @ (Problem::Protected(_) | Problem::Recent(_) | Problem::Interrupted(_)),
                ) => {
                    let (path, error) = problem.describe();
                    report.refused = Some(format!("{path:?}: {error}"));
                    return;
                }
                Err(problem) => {
                    result.stop(problem, Outcome::Refused);
                    if result.outcome == Outcome::NotPermittedByGrant {
                        blocked.insert(item.parent.clone());
                    }
                    None
                }
            };
            prepared.push(parent_id);
        }

        let candidates = plan.items.iter().zip(&mut report.items).zip(prepared);
        for (index, ((item, result), parent_id)) in candidates.enumerate() {
            if hooks.cancelled() {
                report.refused = Some("cleanup was interrupted".into());
                break;
            }
            if let Some(parent_id) = parent_id {
                if blocked.contains(&item.parent) {
                    result.outcome = Outcome::ParentBlocked;
                } else {
                    hooks.before_item(&result.path);
                    let current = match Snapshot::load(self, protection) {
                        Ok(snapshot) => snapshot,
                        Err(error) => {
                            report.refused = Some(error);
                            break;
                        }
                    };
                    if current.config != initial.config
                        || current.states.lanes != initial.states.lanes
                    {
                        let updated = plan.items[index..].iter().try_for_each(|pending| {
                            current.rules(pending, &plan.policy).map(|_| ())
                        });
                        if let Err(error) = updated {
                            report.refused = Some(error);
                            break;
                        }
                    }
                    let rules = match current.rules(item, &plan.policy) {
                        Ok(rules) => rules,
                        Err(error) => {
                            report.refused = Some(error);
                            break;
                        }
                    };
                    remove_item(item, parent_id, &rules, result, hooks);
                    if result.outcome == Outcome::NotPermittedByGrant {
                        blocked.insert(item.parent.clone());
                    }
                }
            }
            if let Err(error) = record(result) {
                report.audit_error = Some(error.to_string());
                break;
            }
        }
    }

    fn validate_plan(&self, plan: &Plan) -> Result<(), String> {
        plan.policy
            .validate_homes(&self.owner_homes)
            .map_err(|error| error.to_string())?;
        if plan.total_expected_bytes
            != plan.items.iter().fold(0u64, |total, item| {
                total.saturating_add(item.expected_bytes)
            })
        {
            return Err("cleanup plan has an inconsistent byte total".to_owned());
        }
        let mut paths = BTreeSet::new();
        let mut identities = BTreeSet::new();
        for item in &plan.items {
            if !is_entry_name(&item.name)
                || !plan.policy.allowed_parents.contains(&item.parent)
                || !plan.policy.allowed_states.contains(&item.state)
                || item.protected_names_seen
                || !paths.insert(item.path())
                || !identities.insert((item.dev, item.ino))
            {
                return Err(format!(
                    "invalid or duplicate cleanup item for {:?}",
                    item.lane
                ));
            }
        }
        for path in &paths {
            if path
                .ancestors()
                .skip(1)
                .any(|parent| paths.contains(parent))
            {
                return Err(format!("nested cleanup item {path:?}"));
            }
        }
        Ok(())
    }
}

struct Snapshot<'a> {
    config: Config,
    states: LaneStates,
    protection: Protection,
    owner_homes: &'a [PathBuf],
    owner_home_ids: Vec<FileId>,
}

impl<'a> Snapshot<'a> {
    fn load(cleaner: &'a Cleaner<'a>, protection: &Protection) -> Result<Self, String> {
        let state_dir: PathBuf = cleaner.state_dir.components().collect();
        open_absolute(&state_dir, OFlags::PATH)
            .map_err(|error| format!("could not open cleanup state: {error}"))?;
        let config = Config::load(&state_dir).map_err(|error| error.to_string())?;
        CleanConfig::for_ledger_homes(&config.ledger, &cleaner.owner_homes)
            .map_err(|error| error.to_string())?;
        let states = LaneStates::load(&state_dir)
            .map_err(|error| format!("could not read current lane states: {error}"))?;
        let mut protection = protection.clone();
        protection.refresh(&config.protected_paths, &config.protected_names);
        protection.refresh(std::slice::from_ref(&state_dir), &[]);
        let owner_home_ids: Vec<_> = cleaner
            .owner_homes
            .iter()
            .filter_map(|home| fs::metadata(home).ok().map(|stat| (stat.dev(), stat.ino())))
            .collect();
        Ok(Self {
            config,
            states,
            protection,
            owner_homes: &cleaner.owner_homes,
            owner_home_ids,
        })
    }

    fn rules(&self, item: &PlanItem, approved: &CleanConfig) -> Result<Rules, String> {
        let ledger = &self.config.ledger;
        let policy = ledger.clean.as_ref().expect("cleanup policy was validated");
        let path = item.path();
        if !policy.allowed_parents.contains(&item.parent) {
            return Err(format!("{path:?} is outside the current allowed parents"));
        }
        let orphan = item.state == CleanState::Orphan;
        let listed = if orphan {
            ledger.orphans.parents.contains(&item.parent)
        } else {
            ledger
                .lanes
                .get(&item.lane)
                .is_some_and(|lane| lane.roots == [path.as_path()])
        };
        let state = CleanState::current(&item.lane, orphan, &self.states)
            .filter(|state| {
                policy.allowed_states.contains(state)
                    && approved.allowed_states.contains(state)
                    && listed
            })
            .ok_or_else(|| format!("{path:?} is outside the current lane or state policy"))?;
        let roots: Vec<_> = ledger
            .lanes
            .iter()
            .filter(|(name, _)| orphan || **name != item.lane)
            .flat_map(|(_, lane)| lane.roots.iter().cloned())
            .collect();
        let mut protection = self.protection.clone();
        protection.refresh(&roots, &[]);
        if self
            .owner_homes
            .iter()
            .any(|home| contains_home(&path, home))
            || protection.check(&path).is_some()
            || protection.has_descendant(&path)
        {
            return Err(format!("{path:?} is protected"));
        }
        let min_days = ledger
            .reclaim_minimum_days(state)
            .max(policy.min_age_days)
            .max(approved.min_age_days);
        Ok(Rules {
            protection,
            owner_home_ids: self.owner_home_ids.clone(),
            min_days,
            now: Timestamp::now(),
        })
    }
}

struct Rules {
    protection: Protection,
    owner_home_ids: Vec<FileId>,
    min_days: u32,
    now: Timestamp,
}

impl Rules {
    fn check(&self, path: &Path, stat: &Stat) -> Result<(), Problem> {
        let id =
            (FileType::from_raw_mode(stat.st_mode) == FileType::Directory).then(|| identity(stat));
        if id.is_some_and(|id| self.owner_home_ids.contains(&id))
            || self.protection.entry_match(path, id).is_some()
        {
            return Err(Problem::Protected(path.to_owned()));
        }
        if self.min_days > 0 {
            let modified = Timestamp::from_unix(stat.st_mtime, stat.st_mtime_nsec as u32);
            if modified
                .is_none_or(|time| (self.now - time).as_secs() / 86_400 < i64::from(self.min_days))
            {
                return Err(Problem::Recent(path.to_owned()));
            }
        }
        Ok(())
    }
}

struct OpenItem {
    parent: OwnedFd,
    parent_id: FileId,
    root: OwnedFd,
    root_stat: Stat,
}

impl OpenItem {
    fn open(
        item: &PlanItem,
        expected_parent: Option<FileId>,
        rules: &Rules,
    ) -> Result<Self, Problem> {
        let path = item.path();
        let error = |error| Problem::Filesystem(path.clone(), error);
        let parent = open_absolute(&item.parent, OFlags::PATH).map_err(error)?;
        let parent_id = identity(&fstat(&parent).map_err(error)?);
        if rules.owner_home_ids.contains(&parent_id) {
            return Err(Problem::Protected(item.parent.clone()));
        }
        if expected_parent.is_some_and(|id| id != parent_id) {
            return Err(error(Errno::STALE));
        }
        let (root, root_stat) =
            open_item(&parent, &item.name, Some((item.dev, item.ino))).map_err(error)?;
        rules.check(&path, &root_stat)?;
        Ok(Self {
            parent,
            parent_id,
            root,
            root_stat,
        })
    }

    fn walk(
        self,
        item: &PlanItem,
        rules: &Rules,
        result: &mut ItemReport,
        mode: WalkMode,
        hooks: &dyn Hooks,
    ) -> Result<(), Problem> {
        let walker = Walk {
            item,
            rules,
            parent_id: self.parent_id,
            result,
            mode,
            hooks,
        };
        walker.run(self.root, &self.root_stat)
    }
}

enum Problem {
    Protected(PathBuf),
    Recent(PathBuf),
    Interrupted(PathBuf),
    Filesystem(PathBuf, Errno),
}

impl Problem {
    fn describe(self) -> (PathBuf, String) {
        match self {
            Self::Protected(path) => (path, "stopped: protected content".to_owned()),
            Self::Recent(path) => (
                path,
                "entry is too recent for the cleanup policy".to_owned(),
            ),
            Self::Interrupted(path) => (path, "cleanup was interrupted".into()),
            Self::Filesystem(path, error) => (path, error.to_string()),
        }
    }
}

fn permission_denied(error: Errno) -> bool {
    matches!(error, Errno::ACCESS | Errno::PERM)
}

fn free_bytes(fd: &OwnedFd) -> rustix::io::Result<u64> {
    let info = fstatfs(fd)?;
    let block_size = if info.f_frsize > 0 {
        info.f_frsize
    } else {
        info.f_bsize
    };
    Ok(info.f_bavail.saturating_mul(block_size as u64))
}

fn remove_item(
    item: &PlanItem,
    parent_id: FileId,
    rules: &Rules,
    result: &mut ItemReport,
    hooks: &dyn Hooks,
) {
    let opened = match OpenItem::open(item, Some(parent_id), rules) {
        Ok(opened) => opened,
        Err(problem) => {
            result.stop(problem, Outcome::Refused);
            return;
        }
    };
    match free_bytes(&opened.parent) {
        Ok(bytes) => result.free_before = Some(bytes),
        Err(error) => {
            result.stop(Problem::Filesystem(item.path(), error), Outcome::Refused);
            return;
        }
    }
    let walker = Walk {
        item,
        rules,
        parent_id,
        result,
        mode: WalkMode::Remove,
        hooks,
    };
    let walked = walker.run(opened.root, &opened.root_stat);
    result.measure_after(&opened.parent);
    match walked {
        Ok(()) if result.failures.is_empty() && result.skipped_mounts.is_empty() => {
            result.outcome = Outcome::Removed;
        }
        Ok(()) => result.outcome = Outcome::Incomplete,
        Err(problem) => result.stop(problem, Outcome::Incomplete),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WalkMode {
    Inspect,
    Remove,
}

struct Walk<'a> {
    item: &'a PlanItem,
    rules: &'a Rules,
    parent_id: FileId,
    result: &'a mut ItemReport,
    mode: WalkMode,
    hooks: &'a dyn Hooks,
}

struct Frame {
    entries: Dir,
    relative: PathBuf,
    id: FileId,
}

impl Frame {
    fn new(fd: OwnedFd, relative: PathBuf, stat: &Stat) -> rustix::io::Result<Self> {
        Ok(Self {
            entries: Dir::new(fd)?,
            relative,
            id: identity(stat),
        })
    }
}

impl Walk<'_> {
    fn run(mut self, root: OwnedFd, stat: &Stat) -> Result<(), Problem> {
        let root_frame = Frame::new(root, PathBuf::new(), stat)
            .map_err(|error| Problem::Filesystem(self.item.path(), error))?;
        let mut stack = vec![root_frame];
        while let Some(frame) = stack.last_mut() {
            if self.hooks.cancelled() {
                return Err(Problem::Interrupted(self.item.path()));
            }
            let entry = match frame.entries.read() {
                Some(Ok(entry)) => entry,
                Some(Err(error)) => {
                    return Err(Problem::Filesystem(
                        self.item.path().join(&frame.relative),
                        error,
                    ))
                }
                None => {
                    let complete = stack.pop().expect("current directory exists");
                    if self.mode == WalkMode::Remove {
                        self.finish_directory(&stack, complete)?;
                    }
                    continue;
                }
            };
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            if let Some(child) = self.visit(frame, name)? {
                stack.push(child);
            }
        }
        Ok(())
    }

    fn visit(&mut self, frame: &Frame, name: &CStr) -> Result<Option<Frame>, Problem> {
        let name_path = Path::new(OsStr::from_bytes(name.to_bytes()));
        let relative = frame.relative.join(name_path);
        let path = self.item.path().join(&relative);
        let error_at = |error| Problem::Filesystem(path.clone(), error);
        // Check names even if an entry disappears or is a mount.
        if self.rules.protection.entry_match(&path, None).is_some() {
            return Err(Problem::Protected(path));
        }
        let dir = frame.entries.fd().map_err(error_at)?;
        let seen = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(error_at)?;
        let is_dir = FileType::from_raw_mode(seen.st_mode) == FileType::Directory;
        if is_dir
            && self
                .rules
                .protection
                .entry_match(&path, Some(identity(&seen)))
                .is_some()
        {
            return Err(Problem::Protected(path));
        }
        if seen.st_dev != self.item.dev {
            self.skip_mount(path);
            return Ok(None);
        }
        let entry = if is_dir {
            open_directory(dir, name_path, OFlags::RDONLY)
        } else {
            open_entry(dir, name_path)
        };
        let fd = match entry {
            Ok(fd) => fd,
            Err(Errno::XDEV) => {
                self.skip_mount(path);
                return Ok(None);
            }
            Err(error) => return Err(error_at(error)),
        };
        let opened = fstat(&fd).map_err(error_at)?;
        if identity(&opened) != identity(&seen) {
            return Err(error_at(Errno::STALE));
        }
        if is_dir && mount_root(&fd).map_err(error_at)? {
            self.skip_mount(path);
            return Ok(None);
        }
        self.rules.check(&path, &opened)?;
        if is_dir {
            return Frame::new(fd, relative, &opened)
                .map(Some)
                .map_err(error_at);
        }
        if self.mode == WalkMode::Remove {
            let current = self.reopen(frame).map_err(error_at)?;
            self.unlink(&current, name_path, identity(&opened), false, path)?;
        }
        Ok(None)
    }

    fn skip_mount(&mut self, path: PathBuf) {
        if self.mode == WalkMode::Remove {
            self.result.skipped_mounts.push(path);
        }
    }

    fn verified_parent(&self) -> rustix::io::Result<OwnedFd> {
        let parent = open_absolute(&self.item.parent, OFlags::PATH)?;
        if identity(&fstat(&parent)?) != self.parent_id {
            return Err(Errno::STALE);
        }
        Ok(parent)
    }

    fn reopen(&self, frame: &Frame) -> rustix::io::Result<OwnedFd> {
        // Recheck the item's name and the active directory from the approved parent
        // before each mutation. An open directory can have been renamed since we read it.
        let parent = self.verified_parent()?;
        let root = open_directory(&parent, &self.item.name, OFlags::PATH)?;
        if identity(&fstat(&root)?) != (self.item.dev, self.item.ino) {
            return Err(Errno::STALE);
        }
        let active = if frame.relative.as_os_str().is_empty() {
            root
        } else {
            open_directory(&root, &frame.relative, OFlags::PATH)?
        };
        if identity(&fstat(&active)?) != frame.id {
            return Err(Errno::STALE);
        }
        Ok(active)
    }

    fn finish_directory(&mut self, stack: &[Frame], frame: Frame) -> Result<(), Problem> {
        let path = self.item.path().join(&frame.relative);
        let (parent, name) = match stack.last() {
            Some(parent) => (
                self.reopen(parent),
                frame.relative.file_name().expect("child has a name"),
            ),
            None => (self.verified_parent(), self.item.name.as_os_str()),
        };
        let parent = parent.map_err(|error| Problem::Filesystem(path.clone(), error))?;
        self.unlink(&parent, Path::new(name), frame.id, true, path)
    }

    fn unlink(
        &mut self,
        parent: &OwnedFd,
        name: &Path,
        expected: FileId,
        directory: bool,
        path: PathBuf,
    ) -> Result<(), Problem> {
        let error_at = |error| Problem::Filesystem(path.clone(), error);
        let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(error_at)?;
        if identity(&stat) != expected {
            return Err(error_at(Errno::STALE));
        }
        // Directory mtimes change during removal. Recheck protection independently of age.
        if self
            .rules
            .protection
            .entry_match(&path, directory.then_some(expected))
            .is_some()
        {
            return Err(Problem::Protected(path));
        }
        let flag = if directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        match unlinkat(parent, name, flag) {
            Ok(()) => Ok(()),
            Err(error) if permission_denied(error) => Err(error_at(error)),
            Err(error) => {
                self.result.failures.push(EntryFailure {
                    path,
                    error: error.to_string(),
                });
                Ok(())
            }
        }
    }
}
