use std::time::Duration;

use chrono::{SecondsFormat, TimeDelta, Utc};
use oxidepm_adapter_sdk::Host;
use oxidepm_adapter_sentinel::rules::logpat::{Action, LogMatch};
use serde::Deserialize;
use serde_json::{json, Value};

const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const HOLD_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn apply(host: Host, mut hit: LogMatch) -> (LogMatch, String) {
    let app = hit.app_id();
    let breaker = hit.action == Action::Breaker;
    let hold_app = if breaker {
        let Some(target) = breaker_hold_target(&host, app).await else {
            return (
                hit,
                "Daemon status did not identify the app hold target".into(),
            );
        };
        target
    } else {
        app
    };
    let cluster = hold_app != app;
    let reason = if breaker {
        "Sentinel login circuit breaker"
    } else {
        "Sentinel log rule matched"
    };
    let (until, expires) = format_hold_expiry(Utc::now(), hit.hold_secs);
    let response = tokio::time::timeout(
        HOLD_TIMEOUT,
        host.request(json!({
            "type": "set_hold",
            "app": {"by": "id", "value": hold_app},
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
    let detail = if cluster {
        format!("Cluster held until {expires}")
    } else {
        format!("Hold set until {expires}")
    };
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
        host.request(json!({"type": "stop", "selector": {"by": "id", "value": app}})),
    )
    .await
    {
        Ok(Ok(response)) if stopped(&response, app) => {
            if cluster {
                "instance stopped or already stopped"
            } else {
                "app stopped or already stopped"
            }
        }
        Ok(Ok(_)) if cluster => "instance could not be stopped on its own",
        Ok(Ok(_)) => "daemon refused the app stop",
        _ if cluster => "daemon did not confirm the instance stop",
        _ => "daemon did not confirm the app stop",
    };
    (hit, format!("{detail}. Stop result: {outcome}"))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StatusResponse {
    Status { apps: Vec<StatusApp> },
}

#[derive(Deserialize)]
struct StatusApp {
    spec: StatusSpec,
}

#[derive(Deserialize)]
struct StatusSpec {
    id: u32,
    name: String,
    instances: u32,
    instance_id: Option<u32>,
}

async fn breaker_hold_target(host: &Host, app: u32) -> Option<u32> {
    // Only the redacted status includes cluster membership fields.
    let response = tokio::time::timeout(STATUS_TIMEOUT, host.request(json!({"type": "status"})))
        .await
        .ok()?
        .ok()?;
    let StatusResponse::Status { apps } = serde_json::from_value(response).ok()?;
    let spec = &apps.iter().find(|row| row.spec.id == app)?.spec;
    let Some(index) = spec.instance_id else {
        return (spec.instances == 1).then_some(app);
    };
    let parent_name = spec.name.strip_suffix(&format!("-{index}"))?;
    apps.iter()
        .map(|row| &row.spec)
        .find(|parent| {
            parent.name == parent_name
                && parent.instance_id.is_none()
                && parent.instances > 1
                && index < parent.instances
        })
        .map(|parent| parent.id)
}

fn format_hold_expiry(
    now: chrono::DateTime<Utc>,
    hold_secs: u64,
) -> (chrono::DateTime<Utc>, String) {
    let until = now + TimeDelta::seconds(hold_secs as i64);
    let expires = until.to_rfc3339_opts(SecondsFormat::AutoSi, true);
    (until, expires)
}

fn stopped(response: &Value, app: u32) -> bool {
    response["type"] == "stopped"
        && response["items"].as_array().is_some_and(|items| {
            matches!(items.as_slice(), [item]
                if item["id"] == app && item["result"]["outcome"] == "ok")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64, nanos: u32) -> chrono::DateTime<Utc> {
        chrono::DateTime::from_timestamp(secs, nanos).unwrap()
    }

    fn millis(time: chrono::DateTime<Utc>) -> i64 {
        time.timestamp_millis()
    }

    #[test]
    fn hold_expiry_uses_auto_si_z_and_exact_millis() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        for (nanos, want_text, want_ms) in [
            (0, "2026-12-10T12:36:56Z", 1_796_906_216_000),
            (120_000_000, "2026-12-10T12:36:56.120Z", 1_796_906_216_120),
            (
                123_400_000,
                "2026-12-10T12:36:56.123400Z",
                1_796_906_216_123,
            ),
            (
                123_456_780,
                "2026-12-10T12:36:56.123456780Z",
                1_796_906_216_123,
            ),
            (
                123_456_789,
                "2026-12-10T12:36:56.123456789Z",
                1_796_906_216_123,
            ),
        ] {
            let (until, text) = format_hold_expiry(at(BASE, nanos), 120);
            assert_eq!(text, want_text, "nanos={nanos}");
            assert_eq!(millis(until), want_ms, "nanos={nanos}");
        }
    }
}
