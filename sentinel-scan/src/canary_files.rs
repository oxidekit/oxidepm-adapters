//! File canaries are checked using metadata alone.

use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use oxidepm_adapter_sentinel::canary::Registry;
use oxidepm_adapter_sentinel::delta::{Key, Reading, Sample, Severity, Subject};
use serde::{Deserialize, Serialize};

use crate::config::CanaryFile;
use crate::git::digest;

type Timestamp = (i64, i64);

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Baseline {
    created_at: u64,
    device: u64,
    inode: u64,
    size: u64,
    accessed: Timestamp,
    modified: Timestamp,
    changed: Timestamp,
}

impl Baseline {
    fn new(created_at: u64, metadata: Metadata) -> Self {
        Self {
            created_at,
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            accessed: (metadata.atime(), metadata.atime_nsec()),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    fn changed(&self, current: &Self) -> bool {
        self.device != current.device
            || self.inode != current.inode
            || self.size != current.size
            || self.modified != current.modified
            || self.changed != current.changed
    }

    fn was_read(&self, current: &Self) -> bool {
        current.accessed > self.accessed && current.accessed > current.modified
    }
}

#[derive(Default)]
pub(crate) struct Check {
    pub baselines: BTreeMap<String, Baseline>,
    pub observations: BTreeMap<Key, Sample>,
    pub not_checked: BTreeMap<String, &'static str>,
}

pub(crate) fn scan(
    files: &[CanaryFile],
    registry: &Registry,
    baselines: &BTreeMap<String, Baseline>,
) -> Check {
    scan_with(files, registry, baselines, |path| {
        fs::symlink_metadata(path)
    })
}

fn scan_with(
    files: &[CanaryFile],
    registry: &Registry,
    baselines: &BTreeMap<String, Baseline>,
    stat: impl Fn(&Path) -> io::Result<Metadata>,
) -> Check {
    let mut result = Check::default();
    for file in files {
        let Some(entry) = registry
            .entries()
            .iter()
            .find(|entry| entry.name == file.canary)
        else {
            result
                .not_checked
                .insert(file.canary.clone(), "unknown canary");
            continue;
        };
        let mut identity = file.canary.as_bytes().to_vec();
        identity.push(0);
        identity.extend_from_slice(file.path.as_os_str().as_encoded_bytes());
        let id = digest(&identity);
        let prior = baselines
            .get(&id)
            .filter(|prior| prior.created_at == entry.created_at);
        if let Some(prior) = prior {
            result.baselines.insert(id.clone(), prior.clone());
        }
        let metadata = match stat(&file.path) {
            Ok(metadata) if metadata.is_file() || prior.is_some() => metadata,
            Ok(_) => {
                result
                    .not_checked
                    .insert(file.canary.clone(), "invalid file type");
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                result.observe(file, "canary_file_missing", format!("stat:{id}:missing"));
                continue;
            }
            Err(error) => {
                result
                    .not_checked
                    .insert(file.canary.clone(), crate::error_kind(error.kind()));
                continue;
            }
        };
        let current = Baseline::new(entry.created_at, metadata);
        let Some(prior) = prior else {
            result.baselines.insert(id, current);
            continue;
        };
        if prior.changed(&current) {
            result.observe(file, "canary_file_changed", stat_id(&id, &current));
        }
        if prior.was_read(&current) {
            let evidence = format!(
                "{}:baseline_atime={}.{:09}",
                stat_id(&id, &current),
                prior.accessed.0,
                prior.accessed.1
            );
            result.observe(file, "canary_file_read", evidence);
        }
    }
    result
}

impl Check {
    fn observe(&mut self, file: &CanaryFile, kind: &str, evidence: String) {
        let key = Key {
            kind: kind.into(),
            subject: Subject::Host(file.canary.clone()),
        };
        let sample = self.observations.entry(key).or_insert_with(|| Sample {
            label: file.canary.clone(),
            severity: Severity::Critical,
            value: Reading::Value(0),
            evidence_ids: Vec::new(),
            detail: None,
        });
        sample.value = Reading::Value(sample.value.numeric().unwrap_or(0) + 1);
        if sample.evidence_ids.len() < 32 {
            sample.evidence_ids.push(evidence);
        }
    }
}

fn stat_id(id: &str, stat: &Baseline) -> String {
    format!(
        "stat:{id}:atime={}.{:09}:mtime={}.{:09}:ctime={}.{:09}",
        stat.accessed.0,
        stat.accessed.1,
        stat.modified.0,
        stat.modified.1,
        stat.changed.0,
        stat.changed.1,
    )
}
