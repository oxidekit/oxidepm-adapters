use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use oxidepm_adapter_sentinel::config::Config as SentinelConfig;
use oxidepm_adapter_sentinel::delta::{Key, Policy, Reading, Sample, Severity, Subject};
use oxidepm_adapter_sentinel::out::{atomic_write, open_private};
use oxidepm_adapter_sentinel::store::Store;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

use crate::config::{valid_label, CanaryFile, Config, Leak};
use crate::confine::{Confined, Opener};
use crate::diffscan::{self, Rules, Watermark};
use crate::git::{digest, Cursor, Metadata, Remote};
use crate::{canary_files, check_running};

const STATE: &str = "repos.json";
const SCANNED: &str = "scanned.json";
const MAX_STATE_BYTES: u64 = 64 * 1024 * 1024;
const ADDED: &str = "repo_remote_added";
const CHANGED: &str = "repo_remote_changed";
const REMOVED: &str = "repo_remote_removed";
const PUSH: &str = "repo_push";
const REFLOG_GAP_KIND: &str = "repo_reflog_gap";
const REFLOG_GAP: &str = "saved reflog position unavailable";

#[derive(Debug, Default, Serialize)]
pub struct ScanReport {
    pub scanned: usize,
    pub refused: Vec<String>,
    pub reflog_gaps: BTreeMap<String, &'static str>,
    pub diff: BTreeMap<String, diffscan::Report>,
    pub canary_files_not_checked: BTreeMap<String, &'static str>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Baseline {
    identity: String,
    remotes: BTreeMap<String, Remote>,
    logs: BTreeMap<String, Cursor>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Scanned {
    repos: BTreeMap<String, Watermark>,
    canary_files: BTreeMap<String, canary_files::Baseline>,
}

type OpenRepository<O> = dyn FnMut(&Path) -> io::Result<O> + Send;

struct Root<O> {
    label: String,
    path: PathBuf,
    opener: Result<O, io::ErrorKind>,
}

pub struct Scanner<O> {
    state: File,
    roots: Vec<Root<O>>,
    open_repository: Box<OpenRepository<O>>,
    baselines: BTreeMap<String, Baseline>,
    scanned: Scanned,
    leak: Leak,
    rules: Rules,
    canary_files: Vec<CanaryFile>,
    store: Store,
    policy: Policy,
}

impl<O> Drop for Scanner<O> {
    fn drop(&mut self) {
        // Release the lock even if the open directory has another descriptor.
        let _ = self.state.unlock();
    }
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
        mut opener: impl FnMut(&Path) -> io::Result<O> + Send + 'static,
    ) -> io::Result<Self> {
        let dir = File::open(state)?;
        dir.try_lock()
            .map_err(|_| io::Error::other("repository scan state is already in use"))?;
        let mut baselines: BTreeMap<String, Baseline> = read_state(&dir, STATE)?;
        let mut scanned: Scanned = read_state(&dir, SCANNED)?;
        let rules = Rules::new(&config.leak)?;
        let roots: Vec<_> = config
            .repos
            .iter()
            .map(|repo| Root {
                label: repo.label.clone(),
                path: repo.path.clone(),
                opener: opener(&repo.path).map_err(|error| error.kind()),
            })
            .collect();
        baselines.retain(|label, _| roots.iter().any(|root| &root.label == label));
        scanned
            .repos
            .retain(|label, _| roots.iter().any(|root| &root.label == label));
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
            open_repository: Box::new(opener),
            baselines,
            scanned,
            leak: config.leak.clone(),
            rules,
            canary_files: config.canary_files.clone(),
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
        self.scan_until(now, &AtomicBool::new(false))
    }

    /// Stop at a scan boundary before publishing a new checkpoint.
    pub fn scan_until(&mut self, now: u64, stopping: &AtomicBool) -> io::Result<ScanReport> {
        check_running(stopping)?;
        let mut reopened = vec![false; self.roots.len()];
        for (index, root) in self.roots.iter_mut().enumerate() {
            check_running(stopping)?;
            let needs_reopen = match &root.opener {
                Err(io::ErrorKind::NotFound) => true,
                Ok(opener) => opener.dir_identity().is_some_and(|held| {
                    use std::os::unix::fs::MetadataExt;
                    std::fs::metadata(&root.path)
                        .map(|meta| (meta.dev(), meta.ino()) != held)
                        .unwrap_or(true)
                }),
                Err(_) => false,
            };
            if needs_reopen {
                root.opener = (self.open_repository)(&root.path).map_err(|error| error.kind());
                reopened[index] = true;
            }
        }
        let mut report = ScanReport::default();
        let mut baselines = self.baselines.clone();
        let mut scanned = self.scanned.clone();
        let canaries = self.store.canaries();
        let files = canary_files::scan(&self.canary_files, canaries, &scanned.canary_files);
        scanned.canary_files = files.baselines;
        report.canary_files_not_checked = files.not_checked;
        let mut changes = files.observations;
        let mut checked = BTreeSet::new();
        let mut diff_complete = BTreeSet::new();
        for (index, already_reopened) in reopened.into_iter().enumerate() {
            check_running(stopping)?;
            let metadata = match self.metadata(&self.roots[index]) {
                Ok(metadata) => Ok(metadata),
                Err(error) if !already_reopened && error.kind() == io::ErrorKind::NotFound => {
                    let path = self.roots[index].path.clone();
                    self.roots[index].opener =
                        (self.open_repository)(&path).map_err(|error| error.kind());
                    self.metadata(&self.roots[index])
                }
                Err(error) => Err(error),
            };
            let root = &self.roots[index];
            let metadata = match metadata {
                Ok(metadata) => metadata,
                Err(error) => {
                    report.refused.push(root.label.clone());
                    let mut diff = diffscan::Report::default();
                    diff.failed(error.kind());
                    report.diff.insert(root.label.clone(), diff);
                    continue;
                }
            };
            let identity = metadata.identity();
            let watermark = scanned.repos.entry(root.label.clone()).or_default();
            if watermark.identity != identity {
                *watermark = Watermark::default();
                watermark.identity = identity;
            }
            let diff = diffscan::scan(
                &metadata,
                watermark,
                &self.leak,
                &self.rules,
                canaries,
                &root.label,
                stopping,
            );
            check_running(stopping)?;
            if diff.report.commits_left == 0 && diff.report.not_checked.is_none() {
                diff_complete.insert(root.label.clone());
            }
            changes.extend(diff.findings);
            report.diff.insert(root.label.clone(), diff.report);

            let result = self.read_root(root, &metadata, stopping);
            check_running(stopping)?;
            let Ok((baseline, observations, reflog_gap)) = result else {
                report.refused.push(root.label.clone());
                continue;
            };
            report.scanned += 1;
            if reflog_gap {
                report.reflog_gaps.insert(root.label.clone(), REFLOG_GAP);
                changes.insert(
                    Key {
                        kind: REFLOG_GAP_KIND.into(),
                        subject: Subject::Host(root.label.clone()),
                    },
                    Sample {
                        label: root.label.clone(),
                        severity: Severity::Warning,
                        value: Reading::Value(1),
                        evidence_ids: vec![format!("scan:{}:reflog_gap", root.label)],
                        detail: Some(REFLOG_GAP.into()),
                    },
                );
            }
            checked.insert(root.label.clone());
            baselines.insert(root.label.clone(), baseline);
            changes.extend(observations);
        }
        let clear: Vec<_> = self
            .store
            .engine()
            .items()
            .map(|(item, _)| &item.key)
            .filter(|key| match &key.subject {
                Subject::Host(label) if key.kind == diffscan::TRUNCATED => {
                    diff_complete.contains(label)
                }
                Subject::Host(subject)
                    if matches!(key.kind.as_str(), ADDED | CHANGED | REMOVED) =>
                {
                    subject
                        .split_once('/')
                        .is_some_and(|(label, _)| checked.contains(label))
                }
                _ => false,
            })
            .filter(|key| !changes.contains_key(*key))
            .cloned()
            .collect();

        check_running(stopping)?;
        let document = state_document(&baselines)?;
        let scanned_document = state_document(&scanned)?;
        // Once publication begins, finish the completed pass before shutting down.
        check_running(stopping)?;
        self.store.update(now, self.policy, |engine| {
            for key in clear {
                engine.observe(key, None, now, self.policy);
            }
            for (key, sample) in changes {
                engine.observe(key, Some(sample), now, self.policy);
            }
        })?;
        // Keep the old cursors if publishing the observations failed.
        atomic_write(&self.state, ".scanned.json.tmp", SCANNED, &scanned_document)?;
        self.scanned = scanned;
        // Publish the reflog positions after the other scan state has been saved.
        atomic_write(&self.state, ".repos.json.tmp", STATE, &document)?;
        self.baselines = baselines;
        Ok(report)
    }

    fn metadata<'a>(&'a self, root: &'a Root<O>) -> io::Result<Metadata<'a, O>> {
        let opener = root
            .opener
            .as_ref()
            .map_err(|kind| io::Error::from(*kind))?;
        Metadata::open(
            opener,
            self.roots
                .iter()
                .filter_map(|root| root.opener.as_ref().ok()),
        )
    }

    fn read_root(
        &self,
        root: &Root<O>,
        metadata: &Metadata<'_, O>,
        stopping: &AtomicBool,
    ) -> io::Result<(Baseline, BTreeMap<Key, Sample>, bool)> {
        let identity = metadata.identity();
        let previous = self
            .baselines
            .get(&root.label)
            .filter(|baseline| baseline.identity == identity);
        let mut remotes = metadata.remotes()?;
        check_running(stopping)?;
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
        let mut reflog_gap = false;
        let mut observations = BTreeMap::new();
        for path in logs {
            check_running(stopping)?;
            let id = digest(path.as_os_str().as_encoded_bytes());
            let prior = previous.and_then(|baseline| baseline.logs.get(&id));
            let Some(log) = metadata.log(&path, prior, previous.is_none())? else {
                continue;
            };
            reflog_gap |= log.gap;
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
            reflog_gap,
        ))
    }
}

fn read_state<T: serde::de::DeserializeOwned + Default>(dir: &File, name: &str) -> io::Result<T> {
    let file = match open_private(dir, name, OFlags::RDONLY) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(io::Error::other(
            "repository scan state exceeds its size limit",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid repository scan state"))
}

fn state_document(state: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut document = serde_json::to_vec(state)?;
    document.push(b'\n');
    if document.len() as u64 > MAX_STATE_BYTES {
        return Err(io::Error::other(
            "repository scan state exceeds its size limit",
        ));
    }
    Ok(document)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_scanner_releases_its_state_lock() {
        let state = tempfile::tempdir().unwrap();
        let config = Config::default();
        let scanner = Scanner::open(state.path(), &config, 1_000).unwrap();
        let duplicate = scanner.state.try_clone().unwrap();
        assert!(Scanner::open(state.path(), &config, 1_000).is_err());

        drop(scanner);
        let reopened = Scanner::open(state.path(), &config, 2_000).unwrap();
        drop(duplicate);
        drop(reopened);
    }
}
