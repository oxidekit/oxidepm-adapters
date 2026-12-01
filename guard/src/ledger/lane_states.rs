use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use chrono::{DateTime, Utc};
use oxidepm_core::fsutil::write_atomic;
use oxidepm_core::validate::check_tag;
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "lane-states.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneState {
    Active,
    Finished,
    Merged,
    Superseded,
}

impl LaneState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Finished => "finished",
            Self::Merged => "merged",
            Self::Superseded => "superseded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneRecord {
    pub state: LaneState,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct LaneStates {
    pub lanes: BTreeMap<String, LaneRecord>,
}

impl LaneStates {
    pub fn load(dir: &Path) -> io::Result<Self> {
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(FILE_NAME))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "lane states must be a regular file with owner-only permissions",
            ));
        }
        Ok(serde_json::from_reader(BufReader::new(file))?)
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        write_atomic(&dir.join(FILE_NAME), &bytes, true)
    }
}

pub fn parse_updates(
    args: &[&str],
    now: DateTime<Utc>,
) -> Result<BTreeMap<String, LaneRecord>, String> {
    let mut updates = BTreeMap::new();
    for arg in args {
        let (lane, state) = arg.split_once('=').ok_or("expected NAME=STATE")?;
        check_tag(lane)?;
        let state = match state {
            "active" => LaneState::Active,
            "finished" => LaneState::Finished,
            "merged" => LaneState::Merged,
            "superseded" => LaneState::Superseded,
            _ => return Err(format!("invalid state {state:?} for lane {lane:?}")),
        };
        if updates
            .insert(
                lane.to_owned(),
                LaneRecord {
                    state,
                    updated_at: now,
                },
            )
            .is_some()
        {
            return Err(format!("lane {lane:?} is listed more than once"));
        }
    }
    Ok(updates)
}
