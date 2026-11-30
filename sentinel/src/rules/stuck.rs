use std::collections::BTreeMap;

use oxidepm_adapter_proto::messages::EventParams;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{sample, status::Operational, status_id, App, Observation};
use crate::config::Rules;
use crate::delta::Severity;

pub type Options = BTreeMap<u32, AppOptions>;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct AppOptions {
    name: String,
    quiet: Option<bool>,
    stuck_after_secs: Option<u64>,
}

pub fn remember(event: &EventParams, options: &mut Options) {
    let Some((app, raw)) = event.app.as_ref().zip(event.options.as_ref()) else {
        return;
    };
    let quiet = raw.get("quiet").and_then(Value::as_bool);
    let stuck_after_secs = raw
        .get("stuck_after_secs")
        .and_then(Value::as_u64)
        .filter(|&secs| secs > 0);
    if quiet.is_some() || stuck_after_secs.is_some() {
        options.insert(
            app.id,
            AppOptions {
                name: app.name.clone(),
                quiet,
                stuck_after_secs,
            },
        );
    } else {
        options.remove(&app.id);
    }
}

fn option<T: Copy>(
    configured: &Map<String, Value>,
    key: &str,
    actual: Option<T>,
    default: T,
) -> Option<T> {
    if configured.contains_key(key) {
        actual
    } else {
        Some(default)
    }
}

pub(super) fn evaluate(
    app: &App,
    live: Option<&Operational>,
    remembered: Option<&AppOptions>,
    rules: &Rules,
    now: u64,
) -> Option<Observation> {
    let id = app.state.app_id;
    let clear = || Some(Observation::app("stuck", id, None));
    if !rules.stuck.enabled() || !matches!(app.state.status.as_str(), "running" | "unhealthy") {
        return clear();
    }

    // Status includes the option names, with values redacted. Only lifecycle events supply
    // values. Wait for them when an app has overrides but its options have yet to arrive.
    let configured = app.spec.adapters.get("sentinel")?.as_object()?;
    let remembered = remembered.filter(|options| options.name == app.spec.name);
    if option(
        configured,
        "quiet",
        remembered.and_then(|options| options.quiet),
        false,
    )? {
        return clear();
    }
    let threshold = option(
        configured,
        "stuck_after_secs",
        remembered.and_then(|options| options.stuck_after_secs),
        rules.stuck.threshold(900),
    )?;
    let age = live?.seconds_since_output?;
    Some(Observation::app(
        "stuck",
        id,
        (age >= threshold)
            .then(|| sample(&app.spec.name, Severity::Warning, age, status_id(now, id))),
    ))
}
