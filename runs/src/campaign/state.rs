//! Private campaign state and its saved specification.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::files::{check_private_dir, invalid, open_private, private_dir};
use crate::record::now_ms;
use crate::skeleton::valid_campaign;
use crate::spec::MAX_BYTES;
use crate::summary::{SummaryRow, SummaryVerdict};

const SCHEMA: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Active,
    Paused,
    Passed,
    Failed,
    Capped,
    Stopped,
}

impl Status {
    pub fn is_final(self) -> bool {
        !matches!(self, Self::Active | Self::Paused)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowStatus {
    Pending,
    Running,
    Passed,
    Failed,
    Capped,
    Skipped,
    Aborted,
    Interrupted,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RowState {
    pub id: String,
    pub status: RowStatus,
    pub run_id: Option<String>,
    pub started_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    pub spent_secs: Option<u64>,
    pub reason: Option<String>,
    pub pgid: Option<u32>,
    pub leader_pid: Option<u32>,
    pub spawned_ms: Option<u64>,
    pub adapter_call_id: Option<String>,
    pub summary: Option<SummaryRow>,
}

impl RowState {
    pub(crate) fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            status: RowStatus::Pending,
            run_id: None,
            started_ms: None,
            ended_ms: None,
            spent_secs: None,
            reason: None,
            pgid: None,
            leader_pid: None,
            spawned_ms: None,
            adapter_call_id: None,
            summary: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SummaryArtifact {
    pub path: PathBuf,
    pub sha256: String,
    pub verdict: SummaryVerdict,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Campaign {
    schema: u32,
    pub name: String,
    pub spec_sha256: String,
    pub spec_path: Option<String>,
    pub cwd: Option<PathBuf>,
    pub scope_hash: String,
    pub status: Status,
    pub reason: Option<String>,
    pub(crate) artifact: Option<SummaryArtifact>,
    pub spent_secs: u64,
    pub spent_units: u64,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub rows: Vec<RowState>,
}

impl Campaign {
    pub fn new<'a>(
        name: &str,
        spec: &[u8],
        scope_hash: String,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let now = now_ms();
        Self {
            schema: SCHEMA,
            name: name.into(),
            spec_sha256: spec_hash(spec),
            spec_path: None,
            cwd: None,
            scope_hash,
            status: Status::Active,
            reason: None,
            artifact: None,
            spent_secs: 0,
            spent_units: 0,
            created_ms: now,
            updated_ms: now,
            rows: ids.into_iter().map(RowState::new).collect(),
        }
    }
}

pub struct CampaignFiles {
    dir: PathBuf,
    name: String,
}

impl CampaignFiles {
    pub fn new(store: &Path, name: &str) -> io::Result<Self> {
        if !valid_campaign(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid campaign name",
            ));
        }
        Ok(Self {
            dir: store.join("campaigns").join(name),
            name: name.into(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn create(&self, state: &Campaign, spec: &[u8]) -> io::Result<()> {
        let parent = self.dir.parent().expect("campaign directory has a parent");
        check_private_dir(parent.parent().expect("campaigns directory has a parent"))?;
        private_dir(parent)?;
        private_dir(&self.dir)?;
        match fs::symlink_metadata(self.dir.join("state.json")) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "campaign already exists",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.write("spec.toml", spec)?;
        self.write("state.json", &serde_json::to_vec(state)?)
    }

    pub fn read(&self) -> io::Result<Campaign> {
        let file = self.open("state.json")?;
        let state: Campaign = serde_json::from_reader(file)?;
        if state.schema != SCHEMA {
            return Err(invalid("unknown campaign schema"));
        }
        if state.name != self.name {
            return Err(invalid("campaign name does not match its state"));
        }
        Ok(state)
    }

    pub fn read_spec(&self, state: &Campaign) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.open("spec.toml")?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES || spec_hash(&bytes) != state.spec_sha256 {
            return Err(invalid("saved spec checksum does not match campaign state"));
        }
        Ok(bytes)
    }

    pub(crate) fn request_stop(&self) -> io::Result<()> {
        self.write("stop", b"")
    }

    pub(crate) fn stop_requested(&self) -> io::Result<bool> {
        match self.open("stop") {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, state: &mut Campaign) -> io::Result<()> {
        state.updated_ms = state.updated_ms.max(now_ms());
        self.write("state.json", &serde_json::to_vec(state)?)
    }

    fn check(&self) -> io::Result<()> {
        for dir in self
            .dir
            .ancestors()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            check_private_dir(dir)?;
        }
        Ok(())
    }

    fn open(&self, filename: &str) -> io::Result<File> {
        self.check()?;
        open_private(&self.dir.join(filename), OpenOptions::new().read(true))
    }

    fn write(&self, filename: &str, bytes: &[u8]) -> io::Result<()> {
        self.check()?;
        let dir = File::open(&self.dir)?;
        let mut file = tempfile::Builder::new()
            .prefix(&format!(".{filename}-"))
            .tempfile_in(&self.dir)?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        file.persist(self.dir.join(filename))?;
        dir.sync_all()
    }
}

fn spec_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn state_and_saved_spec_are_private_and_partial_writes_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let runs = tmp.path().join("runs");
        private_dir(&runs).unwrap();
        let files = CampaignFiles::new(&runs, "nightly").unwrap();
        let spec = b"name = 'nightly'\n";
        let mut state = Campaign::new("nightly", spec, "scope".into(), ["test"]);
        files.create(&state, spec).unwrap();
        for (path, expected) in [
            (files.dir.clone(), 0o700),
            (files.dir.join("state.json"), 0o600),
            (files.dir.join("spec.toml"), 0o600),
        ] {
            assert_eq!(
                path.metadata().unwrap().permissions().mode() & 0o777,
                expected
            );
        }
        let old = fs::read(files.dir.join("state.json")).unwrap();
        let partial = files.dir.join(".state.json-interrupted");
        fs::write(&partial, b"{\"schema\":").unwrap();
        assert_eq!(files.read().unwrap().status, Status::Active);
        assert!(files.create(&state, b"another spec").is_err());
        assert_eq!(files.read_spec(&state).unwrap(), spec);

        state.status = Status::Paused;
        let old_file = File::open(files.dir.join("state.json")).unwrap();
        files.save(&mut state).unwrap();
        let mut previous = Vec::new();
        old_file.take(10240).read_to_end(&mut previous).unwrap();
        assert_eq!(previous, old);
        assert_eq!(files.read().unwrap().status, Status::Paused);
        assert!(partial.is_file());
    }

    #[test]
    fn refuses_an_unknown_schema_public_files_and_links() {
        let tmp = tempfile::tempdir().unwrap();
        let runs = tmp.path().join("runs");
        private_dir(&runs).unwrap();
        let files = CampaignFiles::new(&runs, "nightly").unwrap();
        let spec = b"name = 'nightly'\n";
        let mut state = Campaign::new("nightly", spec, "scope".into(), ["test"]);
        files.create(&state, spec).unwrap();
        let path = files.dir.join("state.json");

        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(files.read().unwrap_err().to_string().contains("private"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        state.schema = 2;
        files.save(&mut state).unwrap();
        assert!(files.read().unwrap_err().to_string().contains("schema"));

        fs::rename(&path, files.dir.join("backup")).unwrap();
        symlink("backup", &path).unwrap();
        assert!(files.read().is_err());

        let spec_path = files.dir.join("spec.toml");
        fs::write(spec_path, b"changed").unwrap();
        assert!(files
            .read_spec(&state)
            .unwrap_err()
            .to_string()
            .contains("checksum"));
    }
}
