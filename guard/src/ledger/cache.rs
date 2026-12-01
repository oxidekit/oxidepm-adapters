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
    pub roots: Vec<PathBuf>,
    pub figure: Figure,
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
