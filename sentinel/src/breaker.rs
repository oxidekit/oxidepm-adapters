use std::time::Duration;

use chrono::{SecondsFormat, TimeDelta, Utc};
use oxidepm_adapter_sdk::Host;
use oxidepm_adapter_sentinel::rules::logpat::{Action, LogMatch};
use serde_json::{json, Value};

const HOLD_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn apply(host: Host, mut hit: LogMatch) -> (LogMatch, String) {
    let app = hit.app_id();
    let selector = json!({"by": "id", "value": app});
    let breaker = hit.action == Action::Breaker;
    let reason = if breaker {
        "Sentinel login circuit breaker"
    } else {
        "Sentinel log rule matched"
    };
    let until = Utc::now() + TimeDelta::seconds(hit.hold_secs as i64);
    let expires = until.to_rfc3339_opts(SecondsFormat::AutoSi, true);
    let response = tokio::time::timeout(
        HOLD_TIMEOUT,
        host.request(json!({
            "type": "set_hold",
            "app": selector,
            "reason": reason,
            "expires": expires,
            "gate_crash_restarts": true,
        })),
    )
    .await;
    match response {
        Ok(Ok(response)) if response["type"] == "ok" => {}
        Ok(Ok(_)) => return (hit, "Daemon refused the app hold".into()),
        _ => return (hit, "Daemon did not confirm the app hold".into()),
    }

    hit.expires_at = hit.expires_at.max(until.timestamp_millis() as u64);
    let detail = format!("Hold set until {expires}");
    if !breaker {
        return (hit, detail);
    }
    if Utc::now() >= until {
        return (
            hit,
            format!("{detail}. The hold expired before the stop request."),
        );
    }

    let outcome = match tokio::time::timeout(
        STOP_TIMEOUT,
        host.request(json!({"type": "stop", "selector": selector})),
    )
    .await
    {
        Ok(Ok(response)) if stopped(&response, app) => "app stopped or already stopped",
        Ok(Ok(_)) => "daemon refused the app stop",
        _ => "daemon did not confirm the app stop",
    };
    (hit, format!("{detail}. Stop result: {outcome}"))
}

fn stopped(response: &Value, app: u32) -> bool {
    response["type"] == "stopped"
        && response["items"].as_array().is_some_and(|items| {
            matches!(items.as_slice(), [item]
                if item["id"] == app && item["result"]["outcome"] == "ok")
        })
}
