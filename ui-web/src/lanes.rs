//! The read-only lane view of registered apps and lane runner files.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, TimeDelta, Utc};
use oxidepm_core::{AppStatus, ProcessTreeStats};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::LanesConfig;
use crate::sources::{clean_text, JsonFile, SourceReport, Sources};

const MAX_NAME_CHARS: usize = 128;
const MAX_FILE_DEPENDENCIES: usize = 64;

#[derive(Serialize)]
pub struct Document {
    schema: u32,
    generated_at: DateTime<Utc>,
    lanes: Vec<Lane>,
    edges: Vec<Edge>,
    sources: DocumentSources,
}

#[derive(Serialize)]
struct DocumentSources {
    daemon: &'static str,
    lanes: SourceReport,
}

#[derive(Serialize)]
struct Lane {
    id: Option<u32>,
    name: String,
    project: Option<String>,
    agent: Option<String>,
    state: &'static str,
    tries: u32,
    waits_on: Vec<String>,
    wait_reason: Option<String>,
    hold_until: Option<DateTime<Utc>>,
    last_output_secs: Option<u64>,
    tree: Option<ProcessTreeStats>,
    stuck: bool,
    last_commit: Option<Commit>,
    verdict: Option<Verdict>,
    stale_since: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
struct Edge {
    from: String,
    to: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum FileState {
    #[default]
    Queued,
    Waiting,
    Running,
    Done,
    Failed,
    Held,
    Stopped,
}

impl FileState {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Held => "held",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Commit {
    hash: String,
    subject: String,
    at: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum VerdictState {
    Pending,
    Pass,
    Fail,
    Hold,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Verdict {
    state: VerdictState,
    link: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneFile {
    schema: u32,
    name: String,
    project: Option<String>,
    agent: Option<String>,
    #[serde(default)]
    state: FileState,
    #[serde(default)]
    waits_on: Vec<String>,
    wait_reason: Option<String>,
    last_commit: Option<Commit>,
    verdict: Option<Verdict>,
}

impl LaneFile {
    fn parse(value: Value) -> Option<Self> {
        let file: Self = serde_json::from_value(value).ok()?;
        if file.schema != 1
            || !valid_name(&file.name)
            || file.waits_on.len() > MAX_FILE_DEPENDENCIES
            || !file.waits_on.iter().all(|name| valid_name(name))
        {
            return None;
        }
        if let Some(commit) = &file.last_commit {
            DateTime::parse_from_rfc3339(&commit.at).ok()?;
        }
        Some(file)
    }
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= MAX_NAME_CHARS
}

#[derive(Deserialize)]
struct App {
    spec: Spec,
    state: RuntimeState,
}

#[derive(Deserialize)]
struct Spec {
    id: u32,
    name: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    depends_on: Vec<String>,
}

#[derive(Deserialize)]
struct RuntimeState {
    status: AppStatus,
    restarts: u32,
}

#[derive(Deserialize)]
struct Snapshot {
    id: u32,
    name: String,
    state: AppStatus,
    restarts: u32,
    seconds_since_output: Option<u64>,
    tree: Option<ProcessTreeStats>,
    hold_reason: Option<String>,
    hold_until: Option<DateTime<Utc>>,
    wait_reason: Option<String>,
}

impl Document {
    pub fn text_lines(&self) -> impl Iterator<Item = String> + '_ {
        self.lanes.iter().map(|lane| {
            format!(
                "{}  {}  {}  {}\n",
                lane.name,
                lane.state,
                lane.agent.as_deref().unwrap_or("-"),
                lane.wait_reason.as_deref().unwrap_or("-"),
            )
        })
    }

    pub fn load(
        apps: &Value,
        snapshots: &Value,
        sources: &Sources,
        config: LanesConfig,
        now: DateTime<Utc>,
    ) -> serde_json::Result<Self> {
        let apps = Vec::<App>::deserialize(apps)?;
        let mut snapshots: HashMap<_, _> = Vec::<Snapshot>::deserialize(snapshots)?
            .into_iter()
            .map(|row| (row.id, row))
            .collect();

        let (mut files, report) = lane_files(sources);
        let mut lanes = Vec::with_capacity(apps.len() + files.len());
        for app in apps {
            let file = files.remove(&clean_text(&app.spec.name));
            let snapshot = snapshots
                .remove(&app.spec.id)
                .filter(|row| row.name == app.spec.name);
            lanes.push(Lane::app(app, snapshot, file, config, now));
        }
        lanes.extend(
            files
                .into_values()
                .map(|file| Lane::file(file, config, now)),
        );

        let edges = lanes
            .iter()
            .flat_map(|lane| {
                lane.waits_on.iter().map(|name| Edge {
                    from: lane.name.clone(),
                    to: name.clone(),
                })
            })
            .collect();
        Ok(Self {
            schema: 1,
            generated_at: now,
            lanes,
            edges,
            sources: DocumentSources {
                daemon: "ok",
                lanes: report,
            },
        })
    }
}

fn lane_files(sources: &Sources) -> (BTreeMap<String, (LaneFile, DateTime<Utc>)>, SourceReport) {
    let mut files = sources.read_dir_json("lanes");
    let mut lanes: BTreeMap<String, (LaneFile, DateTime<Utc>)> = BTreeMap::new();
    let mut invalid = 0;
    for JsonFile { value, modified } in files.by_ref() {
        if let Some(file) = LaneFile::parse(value) {
            if lanes.get(&file.name).is_none_or(|(_, at)| modified > *at) {
                lanes.insert(file.name.clone(), (file, modified));
            }
        } else {
            invalid += 1;
        }
    }
    let mut report = files.report();
    report.files -= invalid;
    report.rejected += invalid;
    (lanes, report)
}

impl Lane {
    fn app(
        app: App,
        snapshot: Option<Snapshot>,
        file: Option<(LaneFile, DateTime<Utc>)>,
        config: LanesConfig,
        now: DateTime<Utc>,
    ) -> Self {
        let state = snapshot.as_ref().map_or(app.state.status, |row| row.state);
        let mut lane = Self::new(clean_text(&app.spec.name), state.as_str());
        lane.id = Some(app.spec.id);
        lane.project = tagged(&app.spec.tags, "project:");
        lane.agent = tagged(&app.spec.tags, "agent:");
        lane.tries = app.state.restarts;
        lane.waits_on = app.spec.depends_on;
        if let Some(row) = snapshot {
            lane.tries = row.restarts;
            lane.hold_until = row.hold_until;
            lane.last_output_secs = row.seconds_since_output;
            lane.tree = row.tree;
            lane.wait_reason = row
                .hold_reason
                .and_then(nonempty_text)
                .or_else(|| row.wait_reason.and_then(nonempty_text));
        }
        lane.stuck = state == AppStatus::Running
            && lane
                .last_output_secs
                .is_some_and(|secs| secs >= config.stuck_after_secs);
        if let Some((file, modified)) = file {
            lane.add_file(file, modified, config, now);
        }
        lane.finish()
    }

    fn file(
        (file, modified): (LaneFile, DateTime<Utc>),
        config: LanesConfig,
        now: DateTime<Utc>,
    ) -> Self {
        let mut lane = Self::new(file.name.clone(), file.state.as_str());
        lane.add_file(file, modified, config, now);
        lane.finish()
    }

    fn new(name: String, state: &'static str) -> Self {
        Self {
            id: None,
            name,
            project: None,
            agent: None,
            state,
            tries: 0,
            waits_on: Vec::new(),
            wait_reason: None,
            hold_until: None,
            last_output_secs: None,
            tree: None,
            stuck: false,
            last_commit: None,
            verdict: None,
            stale_since: None,
        }
    }

    fn add_file(
        &mut self,
        file: LaneFile,
        modified: DateTime<Utc>,
        config: LanesConfig,
        now: DateTime<Utc>,
    ) {
        self.project = self.project.take().or(file.project);
        self.agent = self.agent.take().or(file.agent);
        self.waits_on.extend(file.waits_on);
        self.wait_reason = self
            .wait_reason
            .take()
            .or_else(|| file.wait_reason.and_then(nonempty_text));
        self.last_commit = file.last_commit;
        self.verdict = file.verdict;
        self.stale_since = modified
            .checked_add_signed(TimeDelta::seconds(config.stale_after_secs as i64))
            .filter(|at| *at < now);
    }

    fn finish(mut self) -> Self {
        let mut seen = HashSet::new();
        self.waits_on = self
            .waits_on
            .into_iter()
            .filter_map(nonempty_text)
            .filter(|name| seen.insert(name.clone()))
            .collect();
        if self.wait_reason.is_none() && self.state != "running" {
            let reason = match self.state {
                "stopped" => "stopped on request".to_string(),
                _ if !self.waits_on.is_empty() => {
                    clean_text(&format!("waiting for {}", self.waits_on.join(", ")))
                }
                _ => "no reason recorded".to_string(),
            };
            self.wait_reason = Some(reason);
        }
        self
    }
}

fn tagged(tags: &[String], prefix: &str) -> Option<String> {
    tags.iter()
        .filter_map(|tag| tag.strip_prefix(prefix))
        .find_map(|value| nonempty_text(value.to_string()))
}

fn nonempty_text(text: String) -> Option<String> {
    let clean = clean_text(&text);
    (!clean.trim().is_empty()).then_some(clean)
}
