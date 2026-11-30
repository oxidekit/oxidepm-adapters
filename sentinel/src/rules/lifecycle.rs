use oxidepm_adapter_proto::messages::EventParams;

use super::{sample, status_id, App, Observation};
use crate::config::Rules;
use crate::delta::Severity;

const CRASH_LOOP: &str = "crash_loop";

pub fn event(event: &EventParams, rules: &Rules, now: u64) -> Option<Observation> {
    let app = event.app.as_ref()?;
    let sample = match event.kind.as_str() {
        CRASH_LOOP if rules.crash_loop.enabled() => Some(sample(
            &app.name,
            Severity::Critical,
            event.data.get("restarts")?.as_u64()?,
            format!("event:{}:{now}", event.seq),
        )),
        "started" | "restarted" | "stopped" | CRASH_LOOP => None,
        _ => return None,
    };
    Some(Observation::app(CRASH_LOOP, app.id, sample))
}

pub(super) fn snapshot(app: &App, rules: &Rules, now: u64) -> Observation {
    let state = &app.state;
    let active = rules.crash_loop.enabled()
        && state.status == "errored"
        && state.last_error.as_deref().is_some_and(loop_reason);
    Observation::app(
        CRASH_LOOP,
        state.app_id,
        active.then(|| {
            sample(
                &app.spec.name,
                Severity::Critical,
                state.restarts,
                status_id(now, state.app_id),
            )
        }),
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
