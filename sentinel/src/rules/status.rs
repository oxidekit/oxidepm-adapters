use serde::Deserialize;

use super::{clean, sample, status_id, App, Observation};
use crate::config::{Rule, Rules};
use crate::delta::Severity;

pub(crate) const MIB: u64 = 1024 * 1024;

#[derive(Deserialize)]
pub(super) struct Operational {
    pub id: u32,
    name: String,
    state: String,
    pid: Option<u32>,
    restarts: u64,
    pub seconds_since_output: Option<u64>,
    tree: Option<Tree>,
    hold_reason: Option<String>,
    wait_reason: Option<String>,
}

impl Operational {
    pub fn matches(&self, app: &App) -> bool {
        let state = &app.state;
        self.name == app.spec.name
            && self.state == state.status
            && self.pid == state.pid
            && self.restarts == state.restarts
    }
}

#[derive(Deserialize)]
struct Tree {
    process_count: u32,
    cpu_percent: Option<f64>,
    memory_bytes: Option<u64>,
}

pub(super) fn evaluate(
    app: &App,
    live: Option<&Operational>,
    rules: &Rules,
    now: u64,
) -> impl Iterator<Item = Observation> {
    let state = &app.state;
    let id = state.app_id;
    let item = |value| sample(&app.spec.name, Severity::Warning, value, status_id(now, id));
    let tree = live
        .and_then(|row| row.tree.as_ref())
        .filter(|tree| tree.process_count > 0);
    let cpu = tree
        .and_then(|tree| tree.cpu_percent)
        .filter(|cpu| *cpu >= 0.0);
    let ram = tree
        .and_then(|tree| tree.memory_bytes)
        .map(|bytes| bytes / MIB);
    let running = matches!(state.status.as_str(), "running" | "unhealthy");
    let memory_limit = app.spec.max_memory_mb.filter(|&limit| limit > 0);
    let memory_percent = memory_limit
        .zip(state.memory_bytes)
        .filter(|&(_, bytes)| bytes > 0)
        .map(|(limit, bytes)| percent(bytes, u128::from(limit) * u128::from(MIB)));

    let threshold = |kind, rule: &Rule, applies: bool, reading, default| {
        let observation = if !rule.enabled() || !applies {
            None
        } else {
            let value = reading?;
            (value >= rule.threshold(default)).then(|| item(value))
        };
        Some(Observation::app(kind, id, observation))
    };
    let unhealthy = rules.unhealthy.enabled() && state.status == "unhealthy";
    let held = if !rules.held.enabled() {
        Some(None)
    } else {
        live.map(|row| {
            let (value, reason) = match (&row.hold_reason, row.state.as_str()) {
                (Some(reason), _) => (2, reason.as_str()),
                (None, "waiting") => (1, row.wait_reason.as_deref().unwrap_or("Waiting to start")),
                _ => return None,
            };
            let mut sample = item(value);
            sample.detail = Some(clean(reason));
            Some(sample)
        })
    };
    [
        threshold(
            "tree_cpu",
            &rules.tree_cpu,
            running,
            cpu.map(|cpu| cpu as u64),
            200,
        ),
        threshold("tree_ram", &rules.tree_ram, running, ram, 1024),
        threshold(
            "memory_limit_near",
            &rules.memory_limit_near,
            running && memory_limit.is_some(),
            memory_percent,
            80,
        ),
        Some(Observation::app(
            "unhealthy",
            id,
            unhealthy.then(|| item(1)),
        )),
        held.map(|sample| Observation::app("held", id, sample)),
    ]
    .into_iter()
    .flatten()
}

pub(crate) fn percent(part: u64, total: u128) -> u64 {
    (u128::from(part) * 100 / total)
        .try_into()
        .unwrap_or(u64::MAX)
}
