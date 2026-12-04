//! Scan added lines in local Git history and retain only redacted findings.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::ops::ControlFlow;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use gix_diff::tree::{visit, Recorder, Visit};
use gix_hash::{oid, ObjectId};
use gix_imara_diff::{Algorithm, Diff, InternedInput};
use gix_object::bstr::BStr;
use gix_object::{CommitRefIter, Kind, TreeRefIter};
use oxidepm_adapter_sentinel::canary::{Found, Registry};
use oxidepm_adapter_sentinel::delta::{Key, Reading, Sample, Severity, Subject};
use oxidepm_adapter_sentinel::out::sanitize_text;
use oxidepm_adapter_sentinel::shapes::SECRET_SHAPES;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::config::Leak;
use crate::confine::Opener;
use crate::git::Metadata;
use crate::git_objects::{invalid, Blob, Budget, Objects};

pub(crate) const TRUNCATED: &str = "scan_truncated";
const MAX_IDS: usize = 20_000;
const MAX_ANCHORS: usize = 4_096;
const MAX_EVIDENCE: usize = 32;

pub(crate) struct Rules {
    secrets: Vec<(String, Regex, Severity)>,
    markers: Option<Regex>,
}

impl Rules {
    pub fn new(settings: &Leak) -> io::Result<Self> {
        let secrets = SECRET_SHAPES
            .iter()
            .map(|shape| {
                (
                    format!("leak:{}", shape.id),
                    Regex::new(shape.pattern).expect("valid secret shape"),
                    if shape.critical {
                        Severity::Critical
                    } else {
                        Severity::Warning
                    },
                )
            })
            .collect();
        let markers = if settings.markers.is_empty() {
            None
        } else {
            let pattern = settings
                .markers
                .iter()
                .map(|marker| regex::escape(marker))
                .collect::<Vec<_>>()
                .join("|");
            Some(
                RegexBuilder::new(&pattern)
                    .case_insensitive(settings.marker_case_insensitive)
                    .build()
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "invalid leak markers")
                    })?,
            )
        };
        Ok(Self { secrets, markers })
    }

    fn path(&self, registry: &Registry, path: &BStr) -> String {
        let raw = String::from_utf8_lossy(path.as_ref());
        let clean = sanitize_text(&raw, 120);
        if [&*raw, clean.as_str()].into_iter().any(|part| {
            self.secrets
                .iter()
                .any(|(_, regex, _)| regex.is_match(part))
                || self
                    .markers
                    .as_ref()
                    .is_some_and(|regex| regex.is_match(part))
                || !registry.find(part).is_empty()
        }) {
            "[redacted]".into()
        } else {
            clean
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct Watermark {
    pub identity: String,
    tip: Option<ObjectId>,
    anchors: Vec<ObjectId>,
    scanned: VecDeque<ObjectId>,
    pending: VecDeque<ObjectId>,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub commits_scanned: usize,
    pub skipped_blobs: usize,
    pub commits_left: usize,
    pub remaining_is_lower_bound: bool,
    pub not_checked: Option<&'static str>,
}

impl Report {
    pub(crate) fn failed(&mut self, error: io::ErrorKind) {
        self.not_checked.get_or_insert(crate::error_kind(error));
    }
}

#[derive(Default)]
pub(crate) struct Scan {
    pub report: Report,
    pub findings: BTreeMap<Key, Sample>,
}

pub(crate) fn scan(
    metadata: &Metadata<'_, impl Opener>,
    mark: &mut Watermark,
    settings: &Leak,
    rules: &Rules,
    registry: &Registry,
    label: &str,
    stopping: &AtomicBool,
) -> Scan {
    let budget = Budget::new(
        Duration::from_millis(settings.deadline_ms),
        settings.max_bytes_per_pass,
        stopping,
    );
    let mut scan = Scan::default();
    let (tip, tips) = match metadata.diff_tips() {
        Ok(tips) => tips,
        Err(error) => {
            scan.report.failed(error.kind());
            return scan;
        }
    };
    let hash_kind = tips.first().map(ObjectId::kind);
    let current_format = |id: &ObjectId| hash_kind.is_none_or(|kind| id.kind() == kind);
    let mut completed: BTreeSet<_> = mark
        .anchors
        .iter()
        .chain(&mark.scanned)
        .filter(|id| current_format(id))
        .copied()
        .collect();
    let mut queued = BTreeSet::new();
    let mut pending: VecDeque<_> = mark
        .pending
        .iter()
        .copied()
        .filter(|id| current_format(id) && !completed.contains(id) && queued.insert(*id))
        .collect();
    for &candidate in &tips {
        if !completed.contains(&candidate) && queued.insert(candidate) {
            pending.push_back(candidate);
        }
    }
    let objects = Objects::new(metadata, &budget);
    let mut attempted = 0;
    let mut retry = VecDeque::new();
    let mut scanned = VecDeque::new();
    while let Some(id) = pending.pop_front() {
        if attempted == settings.max_commits_per_pass || budget.check().is_err() {
            pending.push_front(id);
            break;
        }
        attempted += 1;
        let result = read_commit(&objects, &id).and_then(|commit| {
            for parent in commit.parents.iter().rev().copied() {
                if !completed.contains(&parent) && queued.insert(parent) {
                    pending.push_back(parent);
                }
            }
            if pending.len() + retry.len() > MAX_IDS {
                return Err(invalid());
            }
            let parent = commit
                .parents
                .first()
                .map(|id| read_commit(&objects, id))
                .transpose()?;
            let findings = scan_commit(
                &objects,
                &budget,
                settings,
                rules,
                registry,
                label,
                &id,
                parent.map(|commit| commit.tree),
                commit.tree,
            )?;
            budget.check()?;
            Ok(findings)
        });
        match result {
            Ok(findings) => {
                scan.report.commits_scanned += 1;
                scan.report.skipped_blobs += findings.skipped_blobs;
                merge(&mut scan.findings, findings.items);
                completed.insert(id);
                scanned.push_back(id);
            }
            Err(_) if budget.truncated() => {
                pending.push_front(id);
                break;
            }
            Err(error) => {
                scan.report.failed(error.kind());
                retry.push_back(id);
                if pending.len() + retry.len() > MAX_IDS {
                    // Preserve the previous checkpoint if discovery cannot be recorded.
                    let mut failed = Scan::default();
                    failed.report.failed(io::ErrorKind::InvalidData);
                    return failed;
                }
            }
        }
    }

    if !pending.is_empty() {
        scan.report.commits_left = pending.len();
        scan.report.remaining_is_lower_bound = true;
        let detail = format!(
            "window truncated: {} commits left",
            scan.report.commits_left
        );
        scan.findings.insert(
            key(label, TRUNCATED),
            sample(
                label,
                Severity::Warning,
                scan.report.commits_left as u64,
                detail,
            ),
        );
    }
    pending.append(&mut retry);
    mark.pending = pending;
    if tip.is_none_or(|id| completed.contains(&id)) {
        mark.tip = tip;
    }
    mark.anchors.retain(current_format);
    mark.scanned.retain(current_format);
    mark.scanned.append(&mut scanned);
    // Tip boundaries keep a completed branch cheap to check even when its history
    // exceeds the rolling set. The pending queue independently carries its parents.
    for candidate in tips.into_iter().filter(|id| completed.contains(id)) {
        mark.anchors.retain(|id| *id != candidate);
        mark.anchors.push(candidate);
    }
    mark.anchors
        .drain(..mark.anchors.len().saturating_sub(MAX_ANCHORS));
    let anchors: BTreeSet<_> = mark.anchors.iter().collect();
    mark.scanned.retain(|id| !anchors.contains(id));
    let excess = (mark.scanned.len() + mark.anchors.len()).saturating_sub(MAX_IDS);
    mark.scanned.drain(..excess);
    scan
}

struct Commit {
    tree: ObjectId,
    parents: Vec<ObjectId>,
}

fn read_commit(objects: &Objects<'_, '_, impl Opener>, id: &oid) -> io::Result<Commit> {
    let mut bytes = Vec::new();
    objects.metadata_object(id, Kind::Commit, &mut bytes)?;
    let mut commit = CommitRefIter::from_bytes(&bytes, id.kind());
    let tree = commit.tree_id().map_err(|_| invalid())?;
    let mut parents = Vec::new();
    for entry in commit {
        match entry.map_err(|_| invalid())? {
            gix_object::commit::ref_iter::Token::Parent { id } => {
                if parents.len() == MAX_IDS {
                    return Err(invalid());
                }
                parents.push(id);
            }
            _ => break,
        }
    }
    Ok(Commit { tree, parents })
}

#[derive(Default)]
struct Findings {
    items: BTreeMap<Key, Sample>,
    skipped_blobs: usize,
}

struct DiffVisitor<'a, 'repo, O> {
    objects: &'a Objects<'a, 'repo, O>,
    budget: &'a Budget<'a>,
    max_blob_bytes: u64,
    rules: &'a Rules,
    registry: &'a Registry,
    label: &'a str,
    commit: String,
    path: Recorder,
    findings: Findings,
    error: Option<io::Error>,
}

#[allow(clippy::too_many_arguments)]
fn scan_commit<O: Opener>(
    objects: &Objects<'_, '_, O>,
    budget: &Budget<'_>,
    settings: &Leak,
    rules: &Rules,
    registry: &Registry,
    label: &str,
    commit: &oid,
    parent: Option<ObjectId>,
    current: ObjectId,
) -> io::Result<Findings> {
    if parent == Some(current) {
        return Ok(Findings::default());
    }
    let mut before = Vec::new();
    let mut after = Vec::new();
    if let Some(parent) = parent {
        objects.metadata_object(&parent, Kind::Tree, &mut before)?;
    }
    objects.metadata_object(&current, Kind::Tree, &mut after)?;
    let mut visitor = DiffVisitor {
        objects,
        budget,
        max_blob_bytes: settings.max_blob_bytes,
        rules,
        registry,
        label,
        commit: commit.to_hex_with_len(12).to_string(),
        path: Recorder::default(),
        findings: Findings::default(),
        error: None,
    };
    let kind = current.kind();
    let result = gix_diff::tree(
        TreeRefIter::from_bytes(&before, kind),
        TreeRefIter::from_bytes(&after, kind),
        gix_diff::tree::State::default(),
        objects,
        &mut visitor,
    );
    if let Some(error) = visitor.error {
        return Err(error);
    }
    result.map_err(|_| {
        objects
            .take_tree_error()
            .map_or_else(invalid, io::Error::from)
    })?;
    Ok(visitor.findings)
}

impl<O: Opener> Visit for DiffVisitor<'_, '_, O> {
    fn pop_front_tracked_path_and_set_current(&mut self) {
        self.path.pop_front_tracked_path_and_set_current();
    }

    fn push_back_tracked_path_component(&mut self, component: &BStr) {
        self.path.push_back_tracked_path_component(component);
    }

    fn push_path_component(&mut self, component: &BStr) {
        self.path.push_path_component(component);
    }

    fn pop_path_component(&mut self) {
        self.path.pop_path_component();
    }

    fn visit(&mut self, change: visit::Change) -> visit::Action {
        let result = self.budget.check().and_then(|()| self.scan_change(change));
        match result {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => {
                self.error = Some(error);
                ControlFlow::Break(())
            }
        }
    }
}

impl<O: Opener> DiffVisitor<'_, '_, O> {
    fn scan_change(&mut self, change: visit::Change) -> io::Result<()> {
        use visit::Change::*;
        let (current, old) = match change {
            Addition {
                entry_mode, oid, ..
            } if entry_mode.is_blob_or_symlink() => (oid, None),
            Modification {
                previous_entry_mode,
                previous_oid,
                entry_mode,
                oid,
            } if entry_mode.is_blob_or_symlink() && previous_oid != oid => (
                oid,
                previous_entry_mode
                    .is_blob_or_symlink()
                    .then_some(previous_oid),
            ),
            _ => return Ok(()),
        };

        let Blob::Text(after) = self.objects.blob(&current, self.max_blob_bytes)? else {
            self.findings.skipped_blobs += 1;
            return Ok(());
        };
        let before = if let Some(old) = old {
            let Blob::Text(before) = self.objects.blob(&old, self.max_blob_bytes)? else {
                self.findings.skipped_blobs += 1;
                return Ok(());
            };
            before
        } else {
            Vec::new()
        };
        let mut input = InternedInput::default();
        input.update_before(before.split_inclusive(|&byte| byte == b'\n'));
        input.update_after(after.split_inclusive(|&byte| byte == b'\n'));
        let diff = Diff::compute(Algorithm::Histogram, &input);
        for line in diff.hunks().flat_map(|hunk| hunk.after) {
            self.budget.check()?;
            let line_bytes = input.interner[input.after[line as usize]];
            self.scan_line(
                line + 1,
                String::from_utf8_lossy(line_bytes).trim_end_matches(['\n', '\r']),
            );
        }
        Ok(())
    }

    fn scan_line(&mut self, line: u32, text: &str) {
        let rules = self.rules;
        for (rule, regex, severity) in &rules.secrets {
            let hits = regex.find_iter(text).count();
            if hits != 0 {
                self.record(rule, *severity, line, hits as u64);
            }
        }
        if let Some(markers) = &rules.markers {
            let hits = markers.find_iter(text).count();
            if hits != 0 {
                self.record("leak:marker", Severity::Warning, line, hits as u64);
            }
        }
        for found in self.registry.find(text) {
            match found {
                Found::Known(name) => self.record(
                    &format!("canary_commit:{name}"),
                    Severity::Critical,
                    line,
                    1,
                ),
                Found::Unknown => self.record("canary_unknown", Severity::Warning, line, 1),
            }
        }
    }

    fn record(&mut self, kind: &str, severity: Severity, line: u32, hits: u64) {
        let key = key(self.label, kind);
        let item = self.findings.items.entry(key).or_insert_with(|| {
            let path = self.rules.path(self.registry, self.path.path());
            sample(self.label, severity, 0, format!("{path}:{line}"))
        });
        item.value = Reading::Value(item.value.numeric().unwrap_or(0).saturating_add(hits));
        if item.evidence_ids.len() < MAX_EVIDENCE {
            let evidence = format!("diff:{}:{}:{line}", self.label, self.commit);
            if !item.evidence_ids.contains(&evidence) {
                item.evidence_ids.push(evidence);
            }
        }
    }
}

fn merge(total: &mut BTreeMap<Key, Sample>, commit: BTreeMap<Key, Sample>) {
    use std::collections::btree_map::Entry;
    for (key, sample) in commit {
        match total.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(sample);
            }
            Entry::Occupied(mut entry) => {
                let item = entry.get_mut();
                item.value = Reading::Value(
                    item.value
                        .numeric()
                        .unwrap_or(0)
                        .saturating_add(sample.value.numeric().unwrap_or(0)),
                );
                item.evidence_ids.extend(
                    sample
                        .evidence_ids
                        .into_iter()
                        .take(MAX_EVIDENCE - item.evidence_ids.len()),
                );
            }
        }
    }
}

fn key(label: &str, kind: &str) -> Key {
    Key {
        kind: kind.into(),
        subject: Subject::Host(label.into()),
    }
}

fn sample(label: &str, severity: Severity, value: u64, detail: String) -> Sample {
    Sample {
        label: label.into(),
        severity,
        value: Reading::Value(value),
        evidence_ids: Vec::new(),
        detail: Some(detail),
    }
}
