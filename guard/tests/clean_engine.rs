use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use oxidepm_adapter_guard::config::{Config, LedgerConfig};
use oxidepm_adapter_guard::ledger::lane_states::{LaneRecord, LaneState, LaneStates};
use oxidepm_adapter_guard::ledger::plan::{CleanConfig, Plan};
use oxidepm_adapter_guard::ledger::protect::Protection;
use oxidepm_adapter_guard::ledger::scan::{Budget, LaneScan, Step};
use oxidepm_adapter_guard::ledger::{LaneReport, Report};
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
    now: chrono::DateTime<Utc>,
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
            now: Utc::now(),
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

    fn plan_at(&self, now: chrono::DateTime<Utc>) -> Plan {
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
    let mut later = fixture.plan_at(fixture.now + TimeDelta::hours(1));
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
        let plan = fixture.plan_at(fixture.now + TimeDelta::seconds(second));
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
