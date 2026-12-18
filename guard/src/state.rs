use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use oxidepm_core::fsutil::write_atomic;
use oxidepm_time::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::floors::Snapshot;
use crate::holds::{AppHold, HoldRule, Holds};

const STATE_FILE: &str = "state.json";
const MAX_STATE_BYTES: u64 = 1024 * 1024;
const SCHEMA_VERSION: u64 = 2;
const DISK_NOTE_INTERVAL: SignedDuration = SignedDuration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    schema_version: u64,
    snapshot: Option<Snapshot>,
    #[serde(default, skip_serializing_if = "Holds::is_empty")]
    holds: Holds,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    disk_notes: BTreeMap<String, Timestamp>,
}

impl State {
    /// Read the committed state, creating an empty state on first startup.
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        if let Some(state) = Self::load(state_dir)? {
            return Ok(state);
        }
        let mut state = Self::empty();
        state.save(state_dir, Snapshot::default())?;
        Ok(state)
    }

    /// Read the committed state without changing the state directory.
    pub fn read(state_dir: &Path) -> io::Result<Self> {
        Ok(Self::load(state_dir)?.unwrap_or_else(Self::empty))
    }

    fn empty() -> Self {
        Self {
            schema_version: 1,
            snapshot: None,
            holds: Holds::default(),
            disk_notes: BTreeMap::new(),
        }
    }

    fn load(state_dir: &Path) -> io::Result<Option<Self>> {
        let path = state_dir.join(STATE_FILE);
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "state must be a regular file with owner-only permissions",
                ));
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "state must be a regular file with owner-only permissions",
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "state file is too large",
            ));
        }
        let state: Self = serde_json::from_slice(&bytes)?;
        match state.schema_version {
            1 if state.snapshot.is_none() => Ok(Some(state)),
            SCHEMA_VERSION if state.snapshot.is_some() => Ok(Some(state)),
            SCHEMA_VERSION => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "state is missing its resource snapshot",
            )),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported state schema version {} (expected {SCHEMA_VERSION})",
                    state.schema_version
                ),
            )),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.clone().unwrap_or_default()
    }

    pub fn save(&mut self, state_dir: &Path, snapshot: Snapshot) -> io::Result<()> {
        if self.schema_version == SCHEMA_VERSION && self.snapshot.as_ref() == Some(&snapshot) {
            return Ok(());
        }
        let mut next = self.clone();
        next.snapshot = Some(snapshot);
        self.commit(state_dir, next)
    }

    /// Commit the resource sample and reserve audit notes for new hard floor crossings.
    pub fn save_sample(
        &mut self,
        state_dir: &Path,
        snapshot: Snapshot,
        crossings: Vec<String>,
        now: Timestamp,
    ) -> io::Result<Vec<String>> {
        if crossings.is_empty() {
            self.save(state_dir, snapshot)?;
            return Ok(Vec::new());
        }
        let mut next = self.clone();
        next.disk_notes
            .retain(|_, last| now - *last < DISK_NOTE_INTERVAL);
        let mut notes = Vec::new();
        for mount in crossings {
            if let std::collections::btree_map::Entry::Vacant(entry) = next.disk_notes.entry(mount)
            {
                notes.push(format!("mount {} crossed its hard disk floor", entry.key()));
                entry.insert(now);
            }
        }
        next.snapshot = Some(snapshot);
        self.commit(state_dir, next)?;
        Ok(notes)
    }

    pub fn add_hold(
        &mut self,
        state_dir: &Path,
        mut hold: HoldRule,
        now: Timestamp,
    ) -> io::Result<()> {
        hold.validate(now)?;
        hold.reason = hold.reason.trim().to_owned();
        let mut next = self.clone();
        next.holds.active.push(hold);
        self.commit(state_dir, next)
    }

    pub fn active_holds(&self, now: Timestamp) -> impl Iterator<Item = &HoldRule> {
        self.holds
            .active
            .iter()
            .filter(move |hold| hold.expires_at > now)
    }

    pub fn expire_holds(&mut self, state_dir: &Path, now: Timestamp) -> io::Result<()> {
        if self.holds.active.iter().any(|hold| hold.expires_at <= now) {
            let mut next = self.clone();
            next.holds.expire(now);
            self.commit(state_dir, next)?;
        }
        Ok(())
    }

    pub fn lift_holds(&mut self, state_dir: &Path, tag: &str, now: Timestamp) -> io::Result<usize> {
        let mut next = self.clone();
        next.holds.expire(now);
        let before = next.holds.active.len();
        next.holds.active.retain(|hold| hold.tag != tag);
        let lifted = before - next.holds.active.len();
        if lifted != 0 {
            self.commit(state_dir, next)?;
        }
        Ok(lifted)
    }

    /// Reconcile the meter-owned rules without changing any other rule.
    pub fn sync_usage_holds(
        &mut self,
        state_dir: &Path,
        desired: &[HoldRule],
        now: Timestamp,
    ) -> io::Result<bool> {
        for rule in desired {
            rule.validate(now)?;
            if !rule.is_usage_owned() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected a usage hold rule",
                ));
            }
        }
        let existing = self
            .holds
            .active
            .iter()
            .filter(|rule| rule.is_usage_owned());
        if existing.eq(desired) {
            return Ok(false);
        }
        let mut next = self.clone();
        next.holds.active.retain(|rule| !rule.is_usage_owned());
        next.holds.active.extend_from_slice(desired);
        self.commit(state_dir, next)?;
        Ok(true)
    }

    pub fn app_holds(&self) -> &BTreeMap<u32, AppHold> {
        &self.holds.apps
    }

    pub fn record_app_hold(
        &mut self,
        state_dir: &Path,
        id: u32,
        hold: Option<AppHold>,
    ) -> io::Result<()> {
        if self.holds.apps.get(&id) == hold.as_ref() {
            return Ok(());
        }
        let mut next = self.clone();
        match hold {
            Some(hold) => next.holds.apps.insert(id, hold),
            None => next.holds.apps.remove(&id),
        };
        self.commit(state_dir, next)
    }

    fn commit(&mut self, state_dir: &Path, mut next: Self) -> io::Result<()> {
        next.schema_version = SCHEMA_VERSION;
        next.snapshot.get_or_insert_with(Snapshot::default);
        next.write(&state_dir.join(STATE_FILE))?;
        *self = next;
        Ok(())
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(self)?;
        bytes.push(b'\n');
        write_atomic(path, &bytes, true)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn state_round_trips_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        let path = dir.path().join(STATE_FILE);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"schema_version\":2,\"snapshot\":{\"state\":\"ok\",\"metrics\":{}}}\n"
        );
        assert_eq!(State::open(dir.path()).unwrap(), state);
    }

    #[test]
    fn interrupted_write_keeps_the_committed_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        let committed = dir.path().join(STATE_FILE);
        let before = fs::read(&committed).unwrap();

        // Simulate a crash after a partial temporary write and before rename.
        let pending = dir.path().join(".state.json.1234.0.tmp");
        fs::write(&pending, b"{\"schema_version\":").unwrap();

        assert_eq!(State::open(dir.path()).unwrap(), state);
        assert_eq!(fs::read(committed).unwrap(), before);
    }

    #[test]
    fn opens_a_committed_resource_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        write_atomic(
            &path,
            br#"{"schema_version":2,"snapshot":{"state":"freeze","metrics":{"load_1m":{"value":19.5,"level":"freeze","misses":3,"unavailable":false}}}}"#,
            true,
        )
        .unwrap();
        let mut state = State::open(dir.path()).unwrap();
        let snapshot = state.snapshot();
        assert_ne!(snapshot, Snapshot::default());
        state.save(dir.path(), Snapshot::default()).unwrap();
        state.save(dir.path(), snapshot.clone()).unwrap();
        assert_eq!(State::open(dir.path()).unwrap().snapshot(), snapshot);
    }

    #[test]
    fn upgrades_legacy_state_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        let legacy = b"{\"schema_version\":1}\n";
        write_atomic(&path, legacy, true).unwrap();
        let mut state = State::open(dir.path()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), legacy);
        assert_eq!(state.snapshot(), Snapshot::default());
        state.save(dir.path(), Snapshot::default()).unwrap();
        let reopened = State::open(dir.path()).unwrap();
        assert_eq!(reopened.schema_version, SCHEMA_VERSION);
        assert_eq!(reopened, state);
    }

    #[test]
    fn refuses_a_newer_state_version_without_replacing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        let newer = b"{\"schema_version\":3,\"next\":true}\n";
        write_atomic(&path, newer, true).unwrap();

        let error = State::open(dir.path()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error
            .to_string()
            .contains("unsupported state schema version 3"));
        assert_eq!(fs::read(path).unwrap(), newer);
    }

    #[test]
    fn malformed_state_is_preserved_and_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        let malformed = b"{}";
        write_atomic(&path, malformed, true).unwrap();

        let error = State::open(dir.path()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(path).unwrap(), malformed);
    }

    #[test]
    fn refuses_state_with_group_permissions() {
        let dir = tempfile::tempdir().unwrap();
        State::open(dir.path()).unwrap();
        let path = dir.path().join(STATE_FILE);
        fs::set_permissions(path, fs::Permissions::from_mode(0o640)).unwrap();

        let error = State::open(dir.path()).unwrap_err();
        assert!(error.to_string().contains("owner-only permissions"));
    }

    #[test]
    fn refuses_symlink_and_oversized_state_files() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        write_atomic(&target, b"{\"schema_version\":1}\n", true).unwrap();
        let path = dir.path().join(STATE_FILE);
        symlink(&target, &path).unwrap();
        let err = State::open(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        fs::remove_file(&path).unwrap();
        let huge = vec![b' '; 1024 * 1024 + 64];
        write_atomic(&path, &huge, true).unwrap();
        let err = State::open(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("too large"), "{err}");
    }
}
