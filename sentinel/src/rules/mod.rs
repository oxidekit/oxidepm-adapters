use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

use crate::config::Rules;
use crate::delta::{Engine, Key, Policy, Reading, Sample, Severity, Subject};

pub mod heartbeat;
pub mod host;
pub mod keyring;
pub mod lifecycle;
pub mod logpat;
mod status;
mod stuck;

pub use stuck::{remember, Options};

pub struct Observation {
    pub key: Key,
    pub sample: Option<Sample>,
}

impl Observation {
    fn app(kind: &str, subject: u32, sample: Option<Sample>) -> Self {
        Self {
            key: Key {
                kind: kind.into(),
                subject: Subject::App(subject),
            },
            sample,
        }
    }

    fn host(kind: &str, subject: &str, sample: Option<Sample>) -> Self {
        Self {
            key: Key {
                kind: kind.into(),
                subject: Subject::Host(subject.into()),
            },
            sample,
        }
    }

    pub fn apply(self, engine: &mut Engine, now: u64, policy: Policy) {
        engine.observe(self.key, self.sample, now, policy);
    }
}

pub fn sample(label: &str, severity: Severity, value: u64, evidence_id: String) -> Sample {
    Sample {
        label: clean(label),
        severity,
        value: Reading::Value(value),
        evidence_ids: vec![evidence_id],
        detail: None,
    }
}

pub(crate) fn clean(text: &str) -> String {
    clean_with_limit(text, 120)
}

pub(crate) fn clean_with_limit(text: &str, limit: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect()
}

pub fn status_id(now: u64, app: u32) -> String {
    format!("status:{now}:{app}")
}

#[derive(Deserialize)]
struct Response<T> {
    #[serde(rename = "type")]
    kind: String,
    apps: Vec<T>,
}

fn status_rows<T: for<'de> Deserialize<'de>>(value: Value, kind: &str) -> Option<Vec<T>> {
    let response: Response<T> = serde_json::from_value(value).ok()?;
    (response.kind == kind).then_some(response.apps)
}

pub struct AppPoll {
    apps: Vec<App>,
    operational: Option<BTreeMap<u32, status::Operational>>,
}

impl AppPoll {
    pub fn new(specs: Value, operational: Option<Value>) -> Option<Self> {
        Some(Self {
            apps: status_rows(specs, "status")?,
            operational: operational
                .and_then(|value| status_rows::<status::Operational>(value, "status_snapshot"))
                .map(|rows| rows.into_iter().map(|row| (row.id, row)).collect()),
        })
    }

    pub fn complete(&self) -> bool {
        self.operational.as_ref().is_some_and(|rows| {
            self.apps
                .iter()
                .filter(|app| app.spec.adapters.contains_key("sentinel"))
                .all(|app| {
                    rows.get(&app.state.app_id)
                        .is_some_and(|row| row.matches(app))
                })
        })
    }

    pub fn apply(
        self,
        engine: &mut Engine,
        options: &mut stuck::Options,
        rules: &Rules,
        changed: &BTreeSet<u32>,
        now: u64,
        policy: Policy,
    ) {
        let opted_in: BTreeSet<_> = self
            .apps
            .iter()
            .filter(|app| app.spec.adapters.contains_key("sentinel"))
            .map(|app| app.state.app_id)
            .collect();
        let removed: Vec<_> = engine
            .items()
            .map(|(item, _)| &item.key)
            .filter(|key| matches!(key.subject, Subject::App(id) if !opted_in.contains(&id) && !changed.contains(&id)))
            .cloned()
            .collect();
        for key in removed {
            engine.observe(key, None, now, policy);
        }
        options.retain(|id, _| opted_in.contains(id) || changed.contains(id));

        for app in &self.apps {
            let id = app.state.app_id;
            if !opted_in.contains(&id) || changed.contains(&id) {
                continue;
            }
            let live = self
                .operational
                .as_ref()
                .and_then(|rows| rows.get(&id))
                .filter(|row| row.matches(app));
            lifecycle::snapshot(app, rules, now).apply(engine, now, policy);
            let observations = status::evaluate(app, live, rules, now).chain(stuck::evaluate(
                app,
                live,
                options.get(&id),
                rules,
                now,
            ));
            for observation in observations {
                observation.apply(engine, now, policy);
            }
        }
    }
}

#[derive(Deserialize)]
struct App {
    spec: Spec,
    state: State,
}

#[derive(Deserialize)]
struct Spec {
    name: String,
    max_memory_mb: Option<u64>,
    #[serde(default)]
    adapters: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct State {
    app_id: u32,
    status: String,
    pid: Option<u32>,
    #[serde(default)]
    restarts: u64,
    last_error: Option<String>,
    memory_bytes: Option<u64>,
}
