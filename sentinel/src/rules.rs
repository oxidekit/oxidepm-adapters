//! Derive the crash-loop item from structured events and the daemon's status response.

use std::collections::BTreeMap;

use oxidepm_adapter_proto::messages::EventParams;
use oxidepm_adapter_sentinel::delta::{Key, Sample, Severity};
use serde::Deserialize;
use serde_json::Value;

const RULE: &str = "crash_loop";

pub struct Observation {
    pub key: Key,
    pub sample: Option<Sample>,
}

pub fn lifecycle(event: EventParams, now: u64) -> Option<Observation> {
    if event.family != "lifecycle" {
        return None;
    }
    let app = event.app?;
    let sample = match event.kind.as_str() {
        RULE => Some(crash_loop(
            &app.name,
            event.data.get("restarts")?.as_u64()?,
            format!("event:{}:{now}", event.seq),
        )),
        "started" | "restarted" | "stopped" => None,
        _ => return None,
    };
    Some(Observation {
        key: key(app.id),
        sample,
    })
}

pub fn snapshot(response: Value, now: u64) -> Option<BTreeMap<Key, Sample>> {
    let response: Status = serde_json::from_value(response).ok()?;
    if response.kind != "status" {
        return None;
    }
    Some(
        response
            .apps
            .into_iter()
            .filter(|app| app.spec.adapters.contains_key("sentinel"))
            .filter(|app| app.state.status == "errored")
            .filter(|app| app.state.last_error.as_deref().is_some_and(loop_reason))
            .map(|app| {
                let id = app.state.app_id;
                (
                    key(id),
                    crash_loop(
                        &app.spec.name,
                        app.state.restarts,
                        format!("status:{now}:{id}"),
                    ),
                )
            })
            .collect(),
    )
}

// The daemon's terminal crash-loop state uses "errored" with this reason.
fn loop_reason(reason: &str) -> bool {
    reason
        .strip_prefix("crash loop: ")
        .and_then(|detail| detail.strip_suffix(" s"))
        .and_then(|detail| detail.split_once(" exits in "))
        .is_some_and(|(exits, window)| {
            exits.parse::<u32>().is_ok() && window.parse::<u64>().is_ok()
        })
}

fn key(subject: u32) -> Key {
    Key {
        kind: RULE.into(),
        subject,
    }
}

fn crash_loop(label: &str, value: u64, evidence_id: String) -> Sample {
    Sample {
        label: label
            .chars()
            .filter(|c| !c.is_control())
            .take(120)
            .collect(),
        severity: Severity::Critical,
        value,
        evidence_ids: vec![evidence_id],
    }
}

#[derive(Deserialize)]
struct Status {
    #[serde(rename = "type")]
    kind: String,
    apps: Vec<App>,
}

#[derive(Deserialize)]
struct App {
    spec: Spec,
    state: State,
}

#[derive(Deserialize)]
struct Spec {
    name: String,
    #[serde(default)]
    adapters: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct State {
    app_id: u32,
    status: String,
    #[serde(default)]
    restarts: u64,
    last_error: Option<String>,
}
