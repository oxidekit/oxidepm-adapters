pub mod alerts;
pub mod chunks;
pub mod sudoers;
pub mod suggest;
pub mod usage;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{Config, SpaceConfig};
use crate::sample::{Reading, Sample};
use usage::{MountStats, ReadError, Usage};

pub const SYSFS_ROOT: &str = "/sys";

pub type Reports = BTreeMap<String, Report>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub mount: PathBuf,
    pub uuid: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsupported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance_suggestion: Option<String>,
    #[serde(flatten)]
    pub usage: Option<Usage>,
}

impl Report {
    fn read(sysfs: &Path, mount: &Path, config: &SpaceConfig) -> Self {
        let uuid = config.uuid.to_ascii_lowercase();
        let mut report = Self {
            mount: mount.to_owned(),
            uuid,
            available: false,
            unsupported: false,
            reason: None,
            balance_suggestion: None,
            usage: None,
        };
        let result = MountStats::read(mount)
            .map_err(|error| ReadError::Unavailable(format!("statfs: {error}")))
            .and_then(|stats| usage::read(sysfs, &report.uuid, stats));
        match result {
            Ok(usage) => {
                report.available = true;
                report.balance_suggestion =
                    suggest::balance(mount, &usage, config.unallocated_min_bytes);
                report.usage = Some(usage);
            }
            Err(ReadError::NotBtrfs) => report.reason = Some("not btrfs".into()),
            Err(ReadError::Unavailable(reason)) => report.reason = Some(reason),
            Err(ReadError::Unsupported(reason)) => {
                report.unsupported = true;
                report.reason = Some(reason);
            }
        }
        report
    }

    pub fn record_metrics(&self, name: &str, sample: &mut Sample) {
        if let Some(usage) = &self.usage {
            alerts::record(sample, name, usage);
        } else if self.unsupported || self.reason.as_deref() == Some("not btrfs") {
            sample.extend(alerts::names(name).map(|metric| (metric, Reading::Unavailable)));
        }
    }
}

pub struct SpaceSampler {
    filesystems: BTreeMap<String, (PathBuf, SpaceConfig)>,
}

impl SpaceSampler {
    pub fn new(config: &Config) -> Self {
        Self {
            filesystems: config
                .space
                .iter()
                .map(|(name, settings)| {
                    (
                        name.clone(),
                        (config.mounts[&settings.mount].clone(), settings.clone()),
                    )
                })
                .collect(),
        }
    }

    pub fn read(&self, sysfs: &Path) -> Reports {
        self.filesystems
            .iter()
            .map(|(name, (path, config))| (name.clone(), Report::read(sysfs, path, config)))
            .collect()
    }
}
