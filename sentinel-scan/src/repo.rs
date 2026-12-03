use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use oxidepm_adapter_sentinel::config::Config as SentinelConfig;
use oxidepm_adapter_sentinel::delta::{Key, Policy, Reading, Sample, Severity, Subject};
use oxidepm_adapter_sentinel::out::{atomic_write, open_private};
use oxidepm_adapter_sentinel::store::Store;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

use crate::config::{valid_label, Config};
use crate::confine::{Confined, Opener};
use crate::git::{digest, Cursor, Metadata, Remote};

const STATE: &str = "repos.json";
const MAX_STATE_BYTES: u64 = 64 * 1024 * 1024;
const ADDED: &str = "repo_remote_added";
const CHANGED: &str = "repo_remote_changed";
const REMOVED: &str = "repo_remote_removed";
const PUSH: &str = "repo_push";

#[derive(Debug, Default, Serialize)]
pub struct ScanReport {
    pub scanned: usize,
    pub refused: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Baseline {
    identity: String,
    remotes: BTreeMap<String, Remote>,
    logs: BTreeMap<String, Cursor>,
}

struct Root<O> {
    label: String,
    opener: Option<O>,
}

pub struct Scanner<O> {
    state: File,
    roots: Vec<Root<O>>,
    baselines: BTreeMap<String, Baseline>,
    store: Store,
    policy: Policy,
}

impl Scanner<Confined> {
    pub fn open(state: &Path, config: &Config, now: u64) -> io::Result<Self> {
        Self::open_with(state, config, now, Confined::open)
    }
}

impl<O: Opener> Scanner<O> {
    pub fn open_with(
        state: &Path,
        config: &Config,
        now: u64,
        mut opener: impl FnMut(&Path) -> io::Result<O>,
    ) -> io::Result<Self> {
        let dir = File::open(state)?;
        dir.try_lock()
            .map_err(|_| io::Error::other("repository scan state is already in use"))?;
        let mut baselines = read_baselines(&dir)?;
        let roots: Vec<_> = config
            .repos
            .iter()
            .map(|repo| Root {
                label: repo.label.clone(),
                opener: opener(&repo.path).ok(),
            })
            .collect();
        baselines.retain(|label, _| roots.iter().any(|root| &root.label == label));
        let defaults = SentinelConfig::default();
        let store = Store::open_with_outputs(state, defaults.outputs, now)?;
        let policy = Policy {
            debounce_ms: 0,
            rate_limit_ms: 0,
            ..defaults.policy()
        };
        Ok(Self {
            state: dir,
            roots,
            baselines,
            store,
            policy,
        })
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    pub fn policy(&self) -> Policy {
        self.policy
    }

    pub fn scan(&mut self, now: u64) -> io::Result<ScanReport> {
        let mut report = ScanReport::default();
        let mut baselines = self.baselines.clone();
        let mut changes = BTreeMap::new();
        let mut checked = BTreeSet::new();
        for root in &self.roots {
            let result = self.read_root(root);
            let Ok((baseline, observations)) = result else {
                report.refused.push(root.label.clone());
                continue;
            };
            report.scanned += 1;
            checked.insert(root.label.clone());
            baselines.insert(root.label.clone(), baseline);
            changes.extend(observations);
        }
        let clear: Vec<_> = self
            .store
            .engine()
            .items()
            .map(|(item, _)| &item.key)
            .filter(|key| matches!(key.kind.as_str(), ADDED | CHANGED | REMOVED))
            .filter(|key| match &key.subject {
                Subject::Host(subject) => subject
                    .split_once('/')
                    .is_some_and(|(label, _)| checked.contains(label)),
                _ => false,
            })
            .filter(|key| !changes.contains_key(*key))
            .cloned()
            .collect();

        let mut document = serde_json::to_vec(&baselines)?;
        document.push(b'\n');
        if document.len() as u64 > MAX_STATE_BYTES {
            return Err(io::Error::other(
                "repository baseline exceeds its size limit",
            ));
        }
        self.store.update(now, self.policy, |engine| {
            for key in clear {
                engine.observe(key, None, now, self.policy);
            }
            for (key, sample) in changes {
                engine.observe(key, Some(sample), now, self.policy);
            }
        })?;
        // Keep the old cursors if publishing the observations failed.
        atomic_write(&self.state, ".repos.json.tmp", STATE, &document)?;
        self.baselines = baselines;
        Ok(report)
    }

    fn read_root(&self, root: &Root<O>) -> io::Result<(Baseline, BTreeMap<Key, Sample>)> {
        let opener = root
            .opener
            .as_ref()
            .ok_or_else(|| io::Error::other("repository root is unavailable"))?;
        let metadata = Metadata::open(
            opener,
            self.roots.iter().filter_map(|root| root.opener.as_ref()),
        )?;
        let identity = metadata.identity();
        let previous = self
            .baselines
            .get(&root.label)
            .filter(|baseline| baseline.identity == identity);
        let mut remotes = metadata.remotes()?;
        let logs = metadata.logs()?;
        let mut names: BTreeSet<String> = remotes.keys().cloned().collect();
        let refs = metadata.tracking_refs()?;
        for track in refs.iter().map(|path| path.as_path()).chain(
            logs.iter()
                .filter_map(|path| path.strip_prefix("logs/refs/remotes").ok()),
        ) {
            if let Some(name) = remote_name(track, remotes.keys()) {
                names.insert(name.to_owned());
            }
        }
        let labels = aliases(names);
        for (name, remote) in &mut remotes {
            remote.label = labels[name].clone();
        }
        let mut cursors = BTreeMap::new();
        let mut observations = BTreeMap::new();
        for path in logs {
            let id = digest(path.as_os_str().as_encoded_bytes());
            let prior = previous.and_then(|baseline| baseline.logs.get(&id));
            let Some(log) = metadata.log(&path, prior, previous.is_none())? else {
                continue;
            };
            cursors.insert(id, log.cursor);
            if let Ok(relative) = path.strip_prefix("logs/refs/remotes") {
                if let Some(name) = remote_name(relative, remotes.keys()) {
                    if !log.pushes.is_empty() {
                        let remote = &labels[name];
                        let key = key(&root.label, remote, PUSH);
                        let sample = observations
                            .entry(key)
                            .or_insert_with(|| sample(&root.label, remote, 0, Vec::new()));
                        let count = sample
                            .value
                            .numeric()
                            .unwrap_or(0)
                            .saturating_add(log.pushes.len() as u64);
                        sample.value = Reading::Value(count);
                        sample.evidence_ids.extend(
                            log.pushes
                                .iter()
                                .rev()
                                .take(32 - sample.evidence_ids.len())
                                .map(|line| format!("scan:{}:{remote}:{line}", root.label)),
                        );
                    }
                }
            }
        }
        for sample in observations.values_mut() {
            sample.evidence_ids.sort_by_key(|id| {
                id.rsplit(':')
                    .next()
                    .and_then(|line| line.parse::<u64>().ok())
            });
            sample.evidence_ids.dedup();
        }
        let observed: BTreeMap<_, _> = remotes
            .into_iter()
            .map(|(raw, remote)| (digest(raw.as_bytes()), remote))
            .collect();
        let remotes = match previous {
            None => observed,
            Some(previous) => {
                for (id, remote) in &observed {
                    match previous.remotes.get(id) {
                        None => remote_change(&mut observations, &root.label, &remote.label, ADDED),
                        Some(old) if !old.same_urls(remote) => {
                            remote_change(&mut observations, &root.label, &remote.label, CHANGED);
                        }
                        _ => {}
                    }
                }
                for (id, remote) in &previous.remotes {
                    if !observed.contains_key(id) {
                        remote_change(&mut observations, &root.label, &remote.label, REMOVED);
                    }
                }
                previous.remotes.clone()
            }
        };
        Ok((
            Baseline {
                identity,
                remotes,
                logs: cursors,
            },
            observations,
        ))
    }
}

fn read_baselines(dir: &File) -> io::Result<BTreeMap<String, Baseline>> {
    let file = match open_private(dir, STATE, OFlags::RDONLY) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(io::Error::other(
            "repository baseline exceeds its size limit",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid repository baseline"))
}

fn aliases(names: BTreeSet<String>) -> BTreeMap<String, String> {
    let mut aliases = BTreeMap::new();
    let valid: BTreeSet<_> = names.iter().filter(|name| valid_label(name)).collect();
    let mut next = 1;
    for name in &names {
        let label = if valid.contains(name) {
            name.clone()
        } else {
            loop {
                let candidate = format!("remote-{next}");
                next += 1;
                if !valid.contains(&candidate) {
                    break candidate;
                }
            }
        };
        aliases.insert(name.clone(), label);
    }
    aliases
}

fn remote_name<'a>(path: &'a Path, remotes: impl Iterator<Item = &'a String>) -> Option<&'a str> {
    let path = path.to_str()?;
    let known = remotes
        .map(String::as_str)
        .filter(|name| {
            path.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|name| name.len());
    known.or_else(|| path.split_once('/').map(|(name, _)| name))
}

fn key(repo: &str, name: &str, kind: &str) -> Key {
    Key {
        kind: kind.into(),
        subject: Subject::Host(format!("{repo}/{name}")),
    }
}

fn sample(repo: &str, name: &str, value: u64, evidence_ids: Vec<String>) -> Sample {
    Sample {
        label: format!("{repo}/{name}"),
        severity: Severity::Warning,
        value: Reading::Value(value),
        evidence_ids,
        detail: None,
    }
}

fn remote_change(result: &mut BTreeMap<Key, Sample>, repo: &str, name: &str, kind: &str) {
    result.insert(key(repo, name, kind), sample(repo, name, 1, Vec::new()));
}
