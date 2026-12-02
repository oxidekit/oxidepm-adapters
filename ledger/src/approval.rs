use std::io;
use std::time::Duration;

use oxidepm_adapter_sdk::Host;
use oxidepm_core::actor::is_valid_label;
use serde_json::Value;

use crate::files::invalid;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn actor_label(actor: &str, prefix: &str) -> bool {
    actor.strip_prefix(prefix).is_some_and(is_valid_label)
}

pub fn send(host: &Host, request: Value) -> io::Result<Value> {
    // Ledger invocations run on the blocking pool.
    tokio::runtime::Handle::current()
        .block_on(async { tokio::time::timeout(REQUEST_TIMEOUT, host.request(request)).await })
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?
        .map_err(io::Error::other)
}

pub(crate) fn expect(response: Value, kind: &str) -> io::Result<Value> {
    match response["type"].as_str() {
        Some(actual) if actual == kind => Ok(response),
        Some("error") => Err(io::Error::other(format!(
            "{}: {}",
            response["code"].as_str().unwrap_or("approval denied"),
            response["message"]
                .as_str()
                .unwrap_or("approval request failed")
        ))),
        _ => Err(invalid("unexpected approval response")),
    }
}
