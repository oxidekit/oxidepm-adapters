//! Per-lane figures kept between runs in `ledger.json` next to the state file.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use oxidepm_core::fsutil::write_atomic;
use serde::{Deserialize, Serialize};

use super::protect::Protection;

const CACHE_FILE: &str = "ledger.json";
const SCHEMA_VERSION: u64 = 1;

/// How far a figure can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Accuracy {
    Exact,
    UpperBound,
}

/// Whether the lane's roots could be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    Ok,
    Partial,
    Unreachable,
}

/// The result of one completed pass over a lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Figure {
    pub scanned_at: DateTime<Utc>,
    pub reach: Reach,
    pub accuracy: Accuracy,
    /// Sum of file sizes, each inode once.
    pub apparent_bytes: u64,
    /// Sum of allocated blocks, each inode once. Reflinked data is counted in every file.
    pub allocated_bytes: u64,
    /// Bytes only this lane's files use. Known on btrfs.
    pub own_bytes: Option<u64>,
    /// Bytes in extents that other files or snapshots also use. Known on btrfs.
    pub shared_bytes: Option<u64>,
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    /// Directories on another device that the scan did not enter.
    pub skipped_mounts: u64,
    pub unreadable_entries: u64,
    pub filesystem: String,
    pub notes: Vec<String>,
    #[serde(default)]
    pub protected_hits: Vec<String>,
    #[serde(default)]
    pub newest_modified: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedLane {
    #[serde(with = "path_sequences")]
    pub roots: Vec<PathBuf>,
    pub figure: Figure,
}

pub(super) mod path_value {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) struct PathRef<'a>(pub &'a Path);

    impl Serialize for PathRef<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            if let Some(text) = self.0.to_str() {
                serializer.serialize_str(text)
            } else {
                self.0.as_os_str().serialize(serializer)
            }
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    pub(super) enum StoredPath {
        Text(PathBuf),
        Bytes(OsString),
    }

    impl From<StoredPath> for PathBuf {
        fn from(path: StoredPath) -> Self {
            match path {
                StoredPath::Text(path) => path,
                StoredPath::Bytes(bytes) => Self::from(bytes),
            }
        }
    }

    pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        PathRef(path).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        StoredPath::deserialize(deserializer).map(PathBuf::from)
    }
}

pub(super) mod path_sequences {
    use std::path::PathBuf;

    use serde::{Deserialize, Deserializer, Serializer};

    use super::path_value::{PathRef, StoredPath};

    pub fn serialize<C, S>(paths: &C, serializer: S) -> Result<S::Ok, S::Error>
    where
        for<'a> &'a C: IntoIterator<Item = &'a PathBuf>,
        S: Serializer,
    {
        serializer.collect_seq(paths.into_iter().map(|path| PathRef(path)))
    }

    pub fn deserialize<'de, C, D>(deserializer: D) -> Result<C, D::Error>
    where
        C: FromIterator<PathBuf>,
        D: Deserializer<'de>,
    {
        let paths = Vec::<StoredPath>::deserialize(deserializer)?;
        Ok(paths.into_iter().map(PathBuf::from).collect())
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    schema_version: u64,
    #[serde(default)]
    pub(super) protection: Option<Protection>,
    pub lanes: BTreeMap<String, CachedLane>,
}

impl Cache {
    /// Read the cache. A missing, unreadable or unknown file gives an empty cache, since
    /// every figure can be measured again.
    pub fn load(dir: &Path) -> Self {
        let read = || -> io::Result<Self> {
            let text = fs::read_to_string(dir.join(CACHE_FILE))?;
            let cache: Self = serde_json::from_str(&text).map_err(io::Error::other)?;
            if cache.schema_version == SCHEMA_VERSION {
                Ok(cache)
            } else {
                Err(io::Error::other("unsupported ledger cache version"))
            }
        };
        read().unwrap_or_else(|_| Self::empty())
    }

    pub fn empty() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            protection: None,
            lanes: BTreeMap::new(),
        }
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        write_atomic(&dir.join(CACHE_FILE), &bytes, false)
    }
}
