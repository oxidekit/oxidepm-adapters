use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use oxidepm_adapter_guard::config::{Config, LedgerConfig};
use oxidepm_adapter_guard::ledger::clean::{CleanReport, Cleaner, Hooks, Outcome};
use oxidepm_adapter_guard::ledger::lane_states::{LaneRecord, LaneState, LaneStates};
use oxidepm_adapter_guard::ledger::plan::{CleanConfig, Plan};
use oxidepm_adapter_guard::ledger::protect::Protection;
use oxidepm_adapter_guard::ledger::scan::{Budget, LaneScan, Step};
use oxidepm_adapter_guard::ledger::{LaneReport, Report};
use oxidepm_time::{SignedDuration, Timestamp};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

struct Fixture {
    temp: TempDir,
    parent: PathBuf,
    owner_home: PathBuf,
    state_dir: PathBuf,
    policy: CleanConfig,
    report: Report,
    states: LaneStates,
    now: Timestamp,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("build/lanes");
        let owner_home = temp.path().join("home");
        let state_dir = temp.path().join("state");
        for dir in [&parent, &owner_home, &state_dir] {
            fs::create_dir_all(dir).unwrap();
        }
        Self {
            temp,
            policy: CleanConfig {
                allowed_parents: [parent.clone()].into(),
                min_age_days: 0,
                ..CleanConfig::default()
            },
            parent,
            owner_home,
            state_dir,
            report: Report::default(),
            states: LaneStates::default(),
            now: Timestamp::now(),
        }
    }

    fn lane(&mut self, name: &str) -> PathBuf {
        let root = self.parent.join(name);
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested/build"), b"build data").unwrap();
        self.report.lanes.insert(name.to_owned(), scan(&root));
        self.states.lanes.insert(
            name.to_owned(),
            LaneRecord {
                state: LaneState::Merged,
                updated_at: self.now,
            },
        );
        root
    }

    fn plan(&self) -> Plan {
        self.plan_at(self.now)
    }

    fn plan_at(&self, now: Timestamp) -> Plan {
        Plan::build(
            &self.report,
            &self.states,
            &LedgerConfig {
                clean: Some(self.policy.clone()),
                ..LedgerConfig::default()
            },
            &Protection::default(),
            &self.owner_home,
            now,
        )
        .unwrap()
    }
}

fn scan(root: &Path) -> LaneReport {
    let roots = vec![root.to_owned()];
    let mut scanner = LaneScan::start(&roots);
    let figure = loop {
        if let Step::Done { figure, .. } = scanner.step(Budget {
            max_ops: 100,
            max_time: Duration::from_secs(1),
        }) {
            break *figure;
        }
    };
    LaneReport {
        roots,
        scanning: false,
        figure: Some(figure),
        orphan: false,
        contains_lane: false,
    }
}

fn checksum(root: &Path) -> Vec<u8> {
    fn visit(root: &Path, path: &Path, hash: &mut Sha256) {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(path).unwrap();
        hash.update(
            path.strip_prefix(root)
                .unwrap()
                .as_os_str()
                .as_encoded_bytes(),
        );
        hash.update(meta.mode().to_le_bytes());
        hash.update(meta.mtime().to_le_bytes());
        hash.update(meta.mtime_nsec().to_le_bytes());
        if meta.is_symlink() {
            hash.update(fs::read_link(path).unwrap().as_os_str().as_encoded_bytes());
        } else if meta.is_dir() {
            let mut entries: Vec<_> = fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            entries.sort();
            for entry in entries {
                visit(root, &entry, hash);
            }
        } else {
            hash.update(fs::read(path).unwrap());
        }
    }
    let mut hash = Sha256::new();
    visit(root, root, &mut hash);
    hash.finalize().to_vec()
}

#[test]
fn planning_leaves_the_fixture_tree_untouched() {
    let mut fixture = Fixture::new();
    let root = fixture.lane("build");
    let before = checksum(fixture.temp.path());
    let plan = fixture.plan();
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].parent.join(&plan.items[0].name), root);
    assert_eq!(before, checksum(fixture.temp.path()));
    assert!(!fixture.state_dir.join("plans").exists());
}

#[test]
fn planning_requires_direct_children_of_allowed_parents() {
    let mut fixture = Fixture::new();
    fixture.lane("accepted");
    fixture.lane("outside");
    fixture.lane("deep");
    for (lane, base) in [("outside", "elsewhere"), ("deep", "build/lanes/nested")] {
        let path = fixture.temp.path().join(base).join(lane);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("record"), b"build data").unwrap();
        fixture.report.lanes.insert(lane.to_owned(), scan(&path));
    }
    let plan = fixture.plan();
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].lane, "accepted");
    assert_eq!(plan.skipped.len(), 2);
}

#[test]
fn cleanup_config_requires_an_allowed_parent_below_root_and_outside_the_home_itself() {
    let home = std::env::home_dir().unwrap();
    for parent in [Path::new("/"), Path::new("/build/lanes"), &home] {
        let error = Config::parse(&format!(
            "[ledger.clean]\nallowed_parents = [{}]\n",
            serde_json::to_string(parent).unwrap()
        ))
        .unwrap_err();
        assert!(
            error.to_string().starts_with("E_GUARD_CONFIG_CLEAN"),
            "{error}"
        );
    }
    for text in [
        "[ledger.clean]\nallowed_parents = []",
        "[ledger.clean]\nallowed_parents = 'relative'",
        "[ledger.clean]\nallowed_parents = ['/srv/build/lanes']\nallowed_states = ['active']",
    ] {
        let error = Config::parse(text).unwrap_err();
        assert!(
            error.to_string().starts_with("E_GUARD_CONFIG_CLEAN"),
            "{error}"
        );
    }
    let fixture = Fixture::new();
    let result = Plan::build(
        &fixture.report,
        &fixture.states,
        &LedgerConfig::default(),
        &Protection::default(),
        &fixture.owner_home,
        fixture.now,
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .starts_with("E_GUARD_CONFIG_CLEAN"));
}

#[test]
fn digest_depends_on_the_plan_content() {
    let mut fixture = Fixture::new();
    fixture.lane("build");
    let first = fixture.plan();
    let mut later = fixture.plan_at(fixture.now + SignedDuration::from_hours(1));
    assert_ne!(first.plan_id, later.plan_id);
    assert_ne!(first.created_at, later.created_at);
    assert_eq!(first.digest().len(), 64);
    assert_eq!(first.digest(), later.digest());
    later.items[0].ino += 1;
    assert_ne!(first.digest(), later.digest());
}

#[test]
fn saved_plans_are_private_and_keep_the_five_newest() {
    let mut fixture = Fixture::new();
    let root = fixture.lane("build");
    assert!(root.starts_with(fixture.temp.path()));
    assert!(fixture.state_dir.starts_with(fixture.temp.path()));
    let mut saved = Vec::new();
    for second in 0..7 {
        let plan = fixture.plan_at(fixture.now + SignedDuration::from_secs(second));
        plan.save(&fixture.state_dir).unwrap();
        let stored = fixture
            .state_dir
            .join("plans")
            .join(format!("{}.json", plan.plan_id));
        assert_eq!(
            fs::metadata(stored).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(Plan::load(&fixture.state_dir, &plan.plan_id).unwrap(), plan);
        saved.push(plan.plan_id);
    }
    assert_eq!(
        fs::read_dir(fixture.state_dir.join("plans"))
            .unwrap()
            .count(),
        5
    );
    for id in &saved[..2] {
        assert_eq!(
            Plan::load(&fixture.state_dir, id).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }
    for id in &saved[2..] {
        assert!(Plan::load(&fixture.state_dir, id).is_ok());
    }
    assert!(Plan::load(&fixture.state_dir, "../record").is_err());
}

impl Fixture {
    fn configure(&self, protected_paths: &[PathBuf], protected_names: &[&str]) {
        use std::fmt::Write;
        let mut text = format!(
            "protected_paths = {}\nprotected_names = {}\n[ledger.clean]\nallowed_parents = {}\nmin_age_days = {}\nallowed_states = {}\n",
            serde_json::to_string(protected_paths).unwrap(),
            serde_json::to_string(protected_names).unwrap(),
            serde_json::to_string(&self.policy.allowed_parents).unwrap(),
            self.policy.min_age_days,
            serde_json::to_string(&self.policy.allowed_states).unwrap(),
        );
        for (name, lane) in &self.report.lanes {
            assert!(!lane.orphan);
            writeln!(
                text,
                "[ledger.lanes.{name}]\nroots = {}",
                serde_json::to_string(&lane.roots).unwrap()
            )
            .unwrap();
        }
        fs::write(self.state_dir.join("config.toml"), text).unwrap();
        self.states.save(&self.state_dir).unwrap();
    }

    fn apply(&self, plan: &Plan, protection: &Protection, hooks: &impl Hooks) -> CleanReport {
        assert!(self.state_dir.starts_with(self.temp.path()));
        assert!(plan
            .items
            .iter()
            .all(|item| item.path().starts_with(self.temp.path())));
        Cleaner::new(&self.state_dir, &self.owner_home).execute(plan, protection, hooks)
    }
}

struct BeforeItem<F>(F);

impl<F: Fn(&Path)> Hooks for BeforeItem<F> {
    fn before_item(&self, path: &Path) {
        (self.0)(path);
    }
}

fn only_item(report: &CleanReport) -> &oxidepm_adapter_guard::ledger::clean::ItemReport {
    assert!(report.refused.is_none(), "{report:?}");
    assert_eq!(report.items.len(), 1, "{report:?}");
    &report.items[0]
}

#[test]
fn a_new_protected_content_directory_refuses_the_whole_plan() {
    let mut fixture = Fixture::new();
    let first = fixture.lane("first");
    let second = fixture.lane("second");
    fixture.configure(&[], &["evidence"]);
    let plan = fixture.plan();
    assert_eq!(plan.items.len(), 2);
    fs::create_dir_all(second.join("nested/evidence")).unwrap();
    fs::write(second.join("nested/evidence/record"), b"keep").unwrap();
    let before = [checksum(&first), checksum(&second)];
    let report = fixture.apply(&plan, &Protection::default(), &());
    assert!(report.refused.unwrap().contains("protected content"));
    assert_eq!(before, [checksum(&first), checksum(&second)]);
}

#[test]
fn a_new_protected_path_in_config_refuses_the_whole_plan() {
    let mut fixture = Fixture::new();
    let first = fixture.lane("first");
    let second = fixture.lane("second");
    fixture.configure(&[], &[]);
    let plan = fixture.plan();
    assert_eq!(plan.items.len(), 2);
    fixture.configure(&[second.join("nested/build")], &[]);
    let before = [checksum(&first), checksum(&second)];
    let report = fixture.apply(&plan, &Protection::default(), &());
    assert!(report.refused.unwrap().contains("protected"));
    assert_eq!(before, [checksum(&first), checksum(&second)]);
}

#[test]
fn an_active_lane_refuses_the_whole_plan() {
    let mut fixture = Fixture::new();
    let first = fixture.lane("first");
    let second = fixture.lane("second");
    fixture.configure(&[], &[]);
    let plan = fixture.plan();
    assert_eq!(plan.items.len(), 2);
    fixture.states.lanes.get_mut("second").unwrap().state = LaneState::Active;
    fixture.states.save(&fixture.state_dir).unwrap();
    let before = [checksum(&first), checksum(&second)];
    let report = fixture.apply(&plan, &Protection::default(), &());
    assert!(report.refused.unwrap().contains("state policy"));
    assert_eq!(before, [checksum(&first), checksum(&second)]);
}

#[test]
fn an_updated_lane_state_is_checked_before_the_first_removal() {
    let mut fixture = Fixture::new();
    let first = fixture.lane("first");
    let second = fixture.lane("second");
    fixture.configure(&[], &[]);
    let mut plan = fixture.plan();
    plan.items.sort_by(|a, b| a.lane.cmp(&b.lane));
    assert_eq!(plan.items.len(), 2);
    let before = [checksum(&first), checksum(&second)];
    let hooks = BeforeItem(|path: &Path| {
        assert_eq!(path, first);
        let mut states = LaneStates::load(&fixture.state_dir).unwrap();
        states.lanes.get_mut("second").unwrap().state = LaneState::Active;
        states.save(&fixture.state_dir).unwrap();
    });
    let report = fixture.apply(&plan, &Protection::default(), &hooks);
    assert!(report.refused.unwrap().contains("state policy"));
    assert_eq!(before, [checksum(&first), checksum(&second)]);
}

#[test]
fn a_symlink_replacement_is_refused() {
    let mut fixture = Fixture::new();
    let root = fixture.lane("build");
    fixture.configure(&[], &[]);
    let plan = fixture.plan();
    let other = fixture.temp.path().join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("record"), b"keep").unwrap();
    let saved = fixture.temp.path().join("saved");
    let before = checksum(&other);
    let hooks = BeforeItem(|path: &Path| {
        assert_eq!(path, root);
        fs::rename(path, &saved).unwrap();
        symlink(&other, path).unwrap();
    });
    let report = fixture.apply(&plan, &Protection::default(), &hooks);
    assert_eq!(only_item(&report).outcome, Outcome::Refused);
    assert!(root.is_symlink());
    assert_eq!(fs::read(saved.join("nested/build")).unwrap(), b"build data");
    assert_eq!(before, checksum(&other));
}

#[test]
fn a_directory_replacement_is_refused() {
    let mut fixture = Fixture::new();
    let root = fixture.lane("build");
    fixture.configure(&[], &[]);
    let plan = fixture.plan();
    let saved = fixture.temp.path().join("saved");
    let hooks = BeforeItem(|path: &Path| {
        assert_eq!(path, root);
        fs::rename(path, &saved).unwrap();
        fs::create_dir(path).unwrap();
        fs::write(path.join("record"), b"keep").unwrap();
    });
    let report = fixture.apply(&plan, &Protection::default(), &hooks);
    assert_eq!(only_item(&report).outcome, Outcome::Refused);
    assert_eq!(fs::read(root.join("record")).unwrap(), b"keep");
    assert_eq!(fs::read(saved.join("nested/build")).unwrap(), b"build data");
}

#[test]
fn a_symlinked_parent_replacement_is_refused() {
    let mut fixture = Fixture::new();
    let root = fixture.lane("build");
    fixture.configure(&[], &[]);
    let plan = fixture.plan();
    let moved = fixture.temp.path().join("moved");
    let hooks = BeforeItem(|path: &Path| {
        assert_eq!(path, root);
        fs::rename(&fixture.parent, &moved).unwrap();
        symlink(&moved, &fixture.parent).unwrap();
    });
    let report = fixture.apply(&plan, &Protection::default(), &hooks);
    assert_eq!(only_item(&report).outcome, Outcome::Refused);
    assert_eq!(
        fs::read(moved.join("build/nested/build")).unwrap(),
        b"build data"
    );
}

#[test]
fn cleanup_unlinks_symlinks_and_measures_space() {
    let mut fixture = Fixture::new();
    let root = fixture.lane("build");
    let outside = fixture.temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("record"), b"keep").unwrap();
    let before = checksum(&outside);
    symlink(&outside, root.join("nested/link")).unwrap();
    symlink("missing", root.join("dangling")).unwrap();
    fixture.configure(&[], &[]);
    let mut plan = fixture.plan();
    plan.items[0].expected_bytes = u64::MAX;
    plan.total_expected_bytes = u64::MAX;
    let report = fixture.apply(&plan, &Protection::default(), &());
    let item = only_item(&report);
    assert_eq!(item.outcome, Outcome::Removed, "{item:?}");
    assert!(item.failures.is_empty());
    assert_eq!(
        item.freed_bytes,
        Some(
            item.free_after
                .unwrap()
                .saturating_sub(item.free_before.unwrap())
        )
    );
    assert!(item.reclaimed_less_than_expected);
    assert!(!root.exists());
    assert_eq!(before, checksum(&outside));
}

#[test]
fn a_protected_name_seen_during_removal_stops_the_item() {
    let mut fixture = Fixture::new();
    let root = fixture.lane("build");
    fixture.configure(&[], &["evidence"]);
    let plan = fixture.plan();
    let protected = root.join("nested/evidence");
    let hooks = BeforeItem(|path: &Path| {
        assert_eq!(path, root);
        fs::create_dir(&protected).unwrap();
        fs::write(protected.join("record"), b"keep").unwrap();
    });
    let report = fixture.apply(&plan, &Protection::default(), &hooks);
    let item = only_item(&report);
    assert_eq!(item.outcome, Outcome::StoppedProtected);
    assert_eq!(item.failures[0].path, protected);
    assert_eq!(item.failures[0].error, "stopped: protected content");
    assert_eq!(fs::read(protected.join("record")).unwrap(), b"keep");
}

#[test]
fn a_moved_protected_directory_keeps_its_protection() {
    let mut fixture = Fixture::new();
    let root = fixture.lane("build");
    fixture.configure(&[], &[]);
    let plan = fixture.plan();
    let source = fixture.temp.path().join("records");
    let destination = root.join("nested/relocated");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("record"), b"keep").unwrap();
    let protection = Protection::new(std::slice::from_ref(&source), &[]);
    let hooks = BeforeItem(|path: &Path| {
        assert_eq!(path, root);
        fs::rename(&source, &destination).unwrap();
    });
    let report = fixture.apply(&plan, &protection, &hooks);
    let item = only_item(&report);
    assert_eq!(item.outcome, Outcome::StoppedProtected);
    assert_eq!(item.failures[0].path, destination);
    assert_eq!(fs::read(destination.join("record")).unwrap(), b"keep");
}

#[test]
fn a_permission_error_stops_work_in_its_parent() {
    // DAC permissions are used for this fixture on unprivileged hosts.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("directory permission fixture requires an unprivileged user");
        return;
    }
    let mut fixture = Fixture::new();
    let denied = fixture.lane("denied");
    let same_parent = fixture.lane("same");
    let separate = fixture.lane("separate");
    let other_parent = fixture.temp.path().join("other/parent");
    fs::create_dir_all(&other_parent).unwrap();
    let moved = other_parent.join("separate");
    fs::rename(separate, &moved).unwrap();
    fixture.report.lanes.insert("separate".into(), scan(&moved));
    fixture.policy.allowed_parents.insert(other_parent);
    fixture.configure(&[], &[]);
    let mut plan = fixture.plan();
    plan.items.sort_by(|a, b| a.lane.cmp(&b.lane));
    assert_eq!(plan.items.len(), 3);
    let hooks = BeforeItem(|path: &Path| {
        if path == denied {
            fs::set_permissions(path.join("nested"), fs::Permissions::from_mode(0o500)).unwrap();
        }
    });
    let report = fixture.apply(&plan, &Protection::default(), &hooks);
    fs::set_permissions(denied.join("nested"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(report.refused.is_none(), "{report:?}");
    assert_eq!(report.items[0].outcome, Outcome::NotPermittedByGrant);
    assert_eq!(
        serde_json::to_value(&report.items[0]).unwrap()["outcome"],
        "not permitted by the grant"
    );
    assert_eq!(
        report.items[0].failures[0].path,
        denied.join("nested/build")
    );
    assert_eq!(report.items[1].outcome, Outcome::ParentBlocked);
    assert_eq!(report.items[2].outcome, Outcome::Removed);
    assert!(denied.join("nested/build").exists());
    assert!(same_parent.join("nested/build").exists());
    assert!(!moved.exists());
}

#[test]
fn cleanup_does_not_cross_a_nested_bind_mount() {
    check_nested_mount(Fixture::new(), false);
}

fn btrfs_fixture() -> Fixture {
    let root = PathBuf::from(std::env::var_os("OXIDEPM_TEST_CLEAN_BTRFS_ROOT").unwrap());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(root, std::env::temp_dir());
    let fixture = Fixture::new();
    assert!(fixture
        .temp
        .path()
        .canonicalize()
        .unwrap()
        .starts_with(root));
    let stats = rustix::fs::statfs(fixture.temp.path()).unwrap();
    assert_eq!(stats.f_type, 0x9123_683e);
    fixture
}

#[test]
#[ignore = "requires a disposable btrfs image"]
fn cleanup_reflink_reclaims_less_than_the_disk_usage() {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    let mut fixture = btrfs_fixture();
    let root = fixture.lane("build");
    let original = fixture.temp.path().join("original");
    let copy = root.join("copy");
    let mut file = fs::File::create(&original).unwrap();
    let block = vec![42; 1024 * 1024];
    for _ in 0..32 {
        file.write_all(&block).unwrap();
    }
    file.sync_all().unwrap();
    assert!(Command::new("cp")
        .arg("--reflink=always")
        .arg(&original)
        .arg(&copy)
        .status()
        .unwrap()
        .success());
    fs::File::open(&copy).unwrap().sync_all().unwrap();

    fixture.report.lanes.insert("build".into(), scan(&root));
    fixture.configure(&[], &[]);
    let mut plan = fixture.plan();
    // Compare actual free space with the block count conventional disk usage reports.
    let apparent_reclaim = fs::metadata(&copy).unwrap().blocks() * 512;
    assert!(apparent_reclaim >= 32 * 1024 * 1024);
    plan.items[0].expected_bytes = apparent_reclaim;
    plan.total_expected_bytes = apparent_reclaim;
    let report = fixture.apply(&plan, &Protection::default(), &());
    let item = only_item(&report);
    assert_eq!(item.outcome, Outcome::Removed, "{item:?}");
    assert!(item.reclaimed_less_than_expected, "{item:?}");
    assert!(item.freed_bytes.unwrap() < apparent_reclaim / 2, "{item:?}");
    assert_eq!(fs::metadata(original).unwrap().len(), 32 * 1024 * 1024);
    assert!(!root.exists());
}

struct TestMount(std::ffi::CString);

impl TestMount {
    fn bind(source: &Path, target: &Path) -> std::io::Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        let source = std::ffi::CString::new(source.as_os_str().as_bytes()).unwrap();
        let target = std::ffi::CString::new(target.as_os_str().as_bytes()).unwrap();
        // SAFETY: The caller supplies NUL-terminated fixture paths and owns the target.
        if unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        } == 0
        {
            Ok(Self(target))
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

impl Drop for TestMount {
    fn drop(&mut self) {
        // SAFETY: The fixture owns the mount at this NUL-terminated path.
        let status = unsafe { libc::umount2(self.0.as_ptr(), libc::MNT_DETACH) };
        assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
    }
}

#[test]
#[ignore = "requires a disposable btrfs image and mount privileges"]
fn cleanup_keeps_a_nested_mount() {
    check_nested_mount(btrfs_fixture(), true);
}

fn check_nested_mount(mut fixture: Fixture, require_mount: bool) {
    let root = fixture.lane("build");
    let source = fixture.temp.path().join("separate");
    let target = root.join("mounted");
    assert!(source.starts_with(fixture.temp.path()) && target.starts_with(fixture.temp.path()));
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("record"), b"keep").unwrap();
    fixture.configure(&[], &[]);
    let plan = fixture.plan();
    let _mount = match TestMount::bind(&source, &target) {
        Ok(mount) => mount,
        Err(error) if !require_mount && error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("bind mount needs mount privileges: {error}");
            return;
        }
        Err(error) => panic!("bind mount failed: {error}"),
    };
    let report = fixture.apply(&plan, &Protection::default(), &());
    let item = only_item(&report);
    assert_eq!(item.outcome, Outcome::Incomplete, "{item:?}");
    assert_eq!(
        item.skipped_mounts.as_slice(),
        std::slice::from_ref(&target)
    );
    assert_eq!(fs::read(target.join("record")).unwrap(), b"keep");
    assert_eq!(fs::read(source.join("record")).unwrap(), b"keep");
    assert!(item.failures.iter().any(|failure| failure.path == root));
    assert!(!root.join("nested").exists());
}

#[test]
#[ignore = "requires a disposable btrfs image and mount privileges"]
fn cleanup_refuses_a_bind_mount_of_protected_content() {
    let mut fixture = btrfs_fixture();
    let root = fixture.lane("build");
    let source = fixture.temp.path().join("records");
    let target = root.join("alias");
    assert!(source.starts_with(fixture.temp.path()) && target.starts_with(fixture.temp.path()));
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("record"), b"keep").unwrap();
    fixture.configure(std::slice::from_ref(&source), &[]);
    let plan = fixture.plan();
    let protection = Protection::new(std::slice::from_ref(&source), &[]);
    let _mount = TestMount::bind(&source, &target).unwrap();
    assert_eq!(
        protection.check(&target),
        Some(oxidepm_adapter_guard::ledger::protect::Match::Directory)
    );
    let report = fixture.apply(&plan, &protection, &());
    assert!(report.refused.unwrap().contains("protected content"));
    assert_eq!(fs::read(target.join("record")).unwrap(), b"keep");
    assert_eq!(fs::read(root.join("nested/build")).unwrap(), b"build data");
}

#[test]
fn protects_both_user_home_and_oxidepm_home_when_they_differ() {
    let temp = tempfile::tempdir().unwrap();
    let user_home = temp.path().join("users/team/alice");
    let oxidepm_home = temp.path().join("var/lib/oxidepm");
    let state_dir = temp.path().join("var/lib/oxidepm/adapters/state/guard");
    let build_parent = temp.path().join("srv/build/lanes");
    for dir in [&user_home, &oxidepm_home, &state_dir, &build_parent] {
        fs::create_dir_all(dir).unwrap();
    }
    let homes = vec![user_home.clone(), oxidepm_home.clone()];

    // CleanConfig rejects both user_home (3+ components) and oxidepm_home as allowed_parents.
    for forbidden in [&user_home, &oxidepm_home] {
        let ledger = LedgerConfig {
            clean: Some(CleanConfig {
                allowed_parents: [forbidden.clone()].into(),
                min_age_days: 0,
                ..CleanConfig::default()
            }),
            ..LedgerConfig::default()
        };
        let err = CleanConfig::for_ledger_homes(&ledger, &homes).unwrap_err();
        assert!(err.to_string().starts_with("E_GUARD_CONFIG_CLEAN"), "{err}");
    }

    // Plan::build_with_homes skips a lane root containing user_home and a lane root containing oxidepm_home.
    let now = Timestamp::now();
    let user_parent = user_home.parent().unwrap().to_path_buf();
    let ox_parent = oxidepm_home.parent().unwrap().to_path_buf();
    let mut report = Report::default();
    let mut states = LaneStates::default();
    for (name, root) in [
        ("user_lane", user_home.clone()),
        ("ox_lane", oxidepm_home.clone()),
        ("ok_lane", build_parent.join("ok_lane")),
    ] {
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("file"), b"data").unwrap();
        report.lanes.insert(name.to_owned(), scan(&root));
        states.lanes.insert(
            name.to_owned(),
            LaneRecord {
                state: LaneState::Merged,
                updated_at: now,
            },
        );
    }
    let policy = CleanConfig {
        allowed_parents: [user_parent.clone(), ox_parent.clone(), build_parent.clone()].into(),
        min_age_days: 0,
        ..CleanConfig::default()
    };
    let ledger = LedgerConfig {
        clean: Some(policy.clone()),
        ..LedgerConfig::default()
    };
    let plan = Plan::build_with_homes(
        &report,
        &states,
        &ledger,
        &Protection::default(),
        &homes,
        now,
    )
    .unwrap();
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].lane, "ok_lane");
    assert!(plan
        .skipped
        .iter()
        .any(|s| s.lane == "user_lane" && s.reason == "protected"));
    assert!(plan
        .skipped
        .iter()
        .any(|s| s.lane == "ox_lane" && s.reason == "protected"));

    // Cleaner::with_homes refuses a prebuilt plan targeting user_home even if built against oxidepm_home alone.
    let ox_only_plan = Plan::build(
        &report,
        &states,
        &ledger,
        &Protection::default(),
        &oxidepm_home,
        now,
    )
    .unwrap();
    assert!(ox_only_plan.items.iter().any(|i| i.lane == "user_lane"));
    fs::write(
        state_dir.join("config.toml"),
        format!(
            "[ledger.clean]\nallowed_parents = [{}, {}, {}]\nmin_age_days = 0\n\
             [ledger.lanes.user_lane]\nroots = [{}]\n\
             [ledger.lanes.ox_lane]\nroots = [{}]\n\
             [ledger.lanes.ok_lane]\nroots = [{}]\n",
            serde_json::to_string(&user_parent).unwrap(),
            serde_json::to_string(&ox_parent).unwrap(),
            serde_json::to_string(&build_parent).unwrap(),
            serde_json::to_string(&user_home).unwrap(),
            serde_json::to_string(&oxidepm_home).unwrap(),
            serde_json::to_string(&build_parent.join("ok_lane")).unwrap(),
        ),
    )
    .unwrap();
    states.save(&state_dir).unwrap();
    let report =
        Cleaner::with_homes(&state_dir, homes).execute(&ox_only_plan, &Protection::default(), &());
    assert!(
        report
            .refused
            .as_deref()
            .is_some_and(|r| r.contains("protected")),
        "{report:?}"
    );
    assert!(user_home.join("file").exists());
}
