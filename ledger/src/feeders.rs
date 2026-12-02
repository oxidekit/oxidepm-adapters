//! Definitions for reading live row progress.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::Path;

use oxidepm_adapter_proto::messages::ActorView;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

use crate::files::{invalid, PrivateDir};
use crate::lock::is_human;
use crate::paging::PAGE_BYTES;
use crate::{check_id, Store};

const DEFINITIONS: &str = "feeders.json";
const MAX_FEEDERS: usize = 32;

pub type Feeders = BTreeMap<String, Feeder>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "kind")]
pub enum Feeder {
    File {
        file: String,
        done: String,
        total: String,
        max_age_secs: u64,
    },
    Status {
        apps: Vec<String>,
        count: StatusCount,
        max_age_secs: u64,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusCount {
    Running,
}

impl Feeder {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::File { .. } => "file",
            Self::Status { .. } => "status",
        }
    }

    fn validate(&self) -> io::Result<()> {
        let max_age_secs = match self {
            Self::File {
                file,
                done,
                total,
                max_age_secs,
            } => {
                if !(1..=64).contains(&file.len())
                    || file.starts_with('.')
                    || !file
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                {
                    return Err(input("a feeder file name must be 1 to 64 ASCII letters, digits, dots, underscores or hyphens, without a leading dot"));
                }
                if !valid_pointer(done) || !valid_pointer(total) {
                    return Err(input("done and total must be JSON pointers"));
                }
                max_age_secs
            }
            Self::Status {
                apps, max_age_secs, ..
            } => {
                if apps.is_empty() || apps.iter().any(|name| name.is_empty()) {
                    return Err(input("a status feeder requires app names"));
                }
                if apps.iter().collect::<BTreeSet<_>>().len() != apps.len() {
                    return Err(input("status feeder app names must be unique"));
                }
                max_age_secs
            }
        };
        if !(10..=86_400).contains(max_age_secs) {
            return Err(input("max_age_secs must be between 10 and 86400"));
        }
        Ok(())
    }
}

fn valid_pointer(pointer: &str) -> bool {
    (pointer.is_empty() || pointer.starts_with('/'))
        && pointer
            .split('~')
            .skip(1)
            .all(|suffix| suffix.starts_with(['0', '1']))
}

impl Store {
    pub fn feeders(&self) -> io::Result<Feeders> {
        definitions_at(&self.dir)
    }

    pub fn change_feeder(
        &self,
        id: &str,
        spec: Option<Feeder>,
        dry_run: bool,
        actor: &ActorView,
    ) -> io::Result<()> {
        if !is_human(Some(actor)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "only a human actor may change a feeder",
            ));
        }
        check_id(id)?;
        if let Some(spec) = &spec {
            spec.validate()?;
        }
        let lock = self.lock(spec.is_some() && !dry_run, !dry_run)?;
        let dir = lock
            .as_ref()
            .map(|_| PrivateDir::open(&self.dir))
            .transpose()?;
        let mut feeders = dir
            .as_ref()
            .map_or_else(|| Ok(Feeders::new()), read_definitions)?;
        if let Some(spec) = spec {
            if feeders.len() >= MAX_FEEDERS && !feeders.contains_key(id) {
                return Err(input("a ledger can have at most 32 feeders"));
            }
            feeders.insert(id.into(), spec);
        } else if feeders.remove(id).is_none() {
            return Err(input("unknown feeder"));
        }
        let bytes = serde_json::to_vec(&feeders)?;
        if bytes.len() > PAGE_BYTES {
            return Err(input("feeder definitions exceed 192 KiB"));
        }
        if !dry_run {
            dir.expect("live feeder changes hold a ledger lock")
                .write_atomic(DEFINITIONS, &bytes)?;
        }
        Ok(())
    }
}

fn definitions_at(path: &Path) -> io::Result<Feeders> {
    match PrivateDir::open(path) {
        Ok(dir) => read_definitions(&dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Feeders::new()),
        Err(error) => Err(error),
    }
}

fn read_definitions(dir: &PrivateDir) -> io::Result<Feeders> {
    let Some(file) = dir.file(DEFINITIONS, OFlags::RDONLY)? else {
        return Ok(Feeders::new());
    };
    let mut bytes = Vec::new();
    file.take(PAGE_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > PAGE_BYTES {
        return Err(invalid("feeder definitions exceed 192 KiB"));
    }
    let feeders: Feeders =
        serde_json::from_slice(&bytes).map_err(|_| invalid("invalid feeder definitions"))?;
    if feeders.len() > MAX_FEEDERS {
        return Err(invalid("a ledger can have at most 32 feeders"));
    }
    for (id, spec) in &feeders {
        check_id(id)?;
        spec.validate()?;
    }
    Ok(feeders)
}

fn input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
