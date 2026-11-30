use std::time::Duration;

use chrono::{TimeDelta, Utc};
use oxidepm_adapter_sdk::Host;
use oxidepm_adapter_sentinel::delta::Subject;
use oxidepm_adapter_sentinel::rules::logpat::LogMatch;
use serde_json::json;

pub async fn hold(host: Host, mut hit: LogMatch) -> (u32, LogMatch, String) {
    let Subject::App(app) = hit.key.subject else {
        unreachable!("log matches identify an app");
    };
    let until = Utc::now() + TimeDelta::seconds(hit.hold_secs as i64);
    let expires = until.to_rfc3339();
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        host.request(json!({
            "type": "set_hold",
            "app": {"by": "id", "value": app},
            "reason": "Sentinel log rule matched",
            "expires": expires,
            "gate_crash_restarts": true,
        })),
    )
    .await;
    let detail = match response {
        Ok(Ok(response)) if response["type"] == "ok" => {
            hit.expires_at = hit.expires_at.max(until.timestamp_millis() as u64);
            format!("Hold set until {expires}")
        }
        Ok(Ok(_)) => "Daemon refused the app hold".into(),
        _ => "Daemon did not confirm the app hold".into(),
    };
    (app, hit, detail)
}
