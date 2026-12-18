//! Request approval for a named keyring hook and publish its ready signal.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::Path;
use std::time::Duration;

use chrono::DateTime;
use oxidepm_adapter_proto::messages::EventParams;
use oxidepm_adapter_sdk::Host;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::time::{timeout, Instant};

use crate::config::UnlockHookConfig;
use crate::out::{atomic_json, private_directory};
use crate::rules::keyring::State;
use crate::store::Store;

const KIND: &str = "sentinel.keyring-unlock";
const REQUESTER: &str = "adapter:sentinel";
const HOST_TIMEOUT: Duration = Duration::from_secs(5);

pub struct UnlockHook<'a> {
    config: &'a UnlockHookConfig,
    digest: String,
    pending: BTreeMap<String, Instant>,
    current: Option<String>,
}

impl<'a> UnlockHook<'a> {
    pub fn new(config: &'a UnlockHookConfig) -> Self {
        let digest = format!("{:x}", Sha256::digest(format!("{KIND}\n{}", config.name)));
        Self {
            config,
            digest,
            pending: BTreeMap::new(),
            current: None,
        }
    }

    pub async fn observe(
        &mut self,
        state: State,
        store: &mut Store,
        host: &Host,
        now: u64,
    ) -> io::Result<Option<String>> {
        let locked = match state {
            State::Locked => true,
            State::Unlocked | State::Absent => false,
            State::Unknown(_) => return Ok(None),
        };
        if !locked {
            self.current = None;
        }
        if !store.observe_keyring_lock(locked, now)? {
            return Ok(None);
        }

        let name = &self.config.name;
        let purpose = format!(
            "Run the keyring unlock helper named {name}. The helper asks you for the password; Sentinel never sees it."
        );
        let response = request(
            host,
            json!({
                "type": "approval.request",
                "kind": KIND,
                "subject": name,
                "subject_sha256": self.digest,
                "purpose": purpose,
                "ttl_secs": self.config.ttl_secs
            }),
        )
        .await;
        let Some(approval) = self.approval(&response, "pending") else {
            let code = match response["code"].as_str() {
                Some("E_POLICY_DENIED") => " (E_POLICY_DENIED)",
                _ => "",
            };
            return Ok(Some(format!("approval request refused{code}")));
        };
        let Some(id) = approval["id"].as_str().filter(|id| valid_id(id)) else {
            return Ok(Some("approval request returned an invalid id".into()));
        };
        let now = Instant::now();
        self.pending.retain(|_, until| *until > now);
        self.pending
            .insert(id.into(), now + Duration::from_secs(self.config.ttl_secs));
        self.current = Some(id.into());
        Ok(Some(format!("approval requested ({id})")))
    }

    pub async fn event(
        &mut self,
        event: &EventParams,
        host: &Host,
        state: &Path,
    ) -> Option<String> {
        let data = &event.data;
        if data.get("kind").and_then(Value::as_str) != Some(KIND)
            || data.get("requester").and_then(Value::as_str) != Some(REQUESTER)
        {
            return None;
        }
        let id = data.get("id")?.as_str()?;
        let decision = data.get("state")?.as_str()?;
        if !matches!(decision, "approved" | "denied" | "expired" | "cancelled")
            || self.pending.remove(id).is_none()
        {
            return None;
        }

        let detail = if decision == "approved" {
            self.consume(host, state, id).await
        } else {
            format!("approval {decision} ({id})")
        };
        (self.current.as_deref() == Some(id)).then_some(detail)
    }

    async fn consume(&self, host: &Host, state: &Path, id: &str) -> String {
        let name = &self.config.name;
        let response = request(
            host,
            json!({
                "type": "approval.consume",
                "id": id,
                "kind": KIND,
                "subject": name,
                "subject_sha256": self.digest
            }),
        )
        .await;
        let consumed_at = self
            .approval(&response, "consumed")
            .filter(|approval| approval["id"] == id)
            .and_then(|approval| approval["consumed_at"].as_str())
            .and_then(parse_consumed_at_ms);
        let Some(consumed_at) = consumed_at else {
            let code = match response["code"].as_str() {
                Some("E_POLICY_DENIED") => " (E_POLICY_DENIED)",
                _ => "",
            };
            return format!("approval consume refused ({id}){code}");
        };

        match write_ready(state, name, id, consumed_at) {
            Ok(()) => format!("approval consumed ({id})"),
            Err(error) => {
                eprintln!(
                    "Sentinel could not write the keyring hook signal: {:?}",
                    error.kind()
                );
                format!("approval consumed but signal could not be written ({id})")
            }
        }
    }

    fn approval<'b>(&self, response: &'b Value, state: &str) -> Option<&'b Value> {
        let row = &response["approval"];
        (response["type"] == "approval"
            && row["state"] == state
            && row["kind"] == KIND
            && row["subject"] == self.config.name
            && row["subject_sha256"] == self.digest
            && row["requester"] == REQUESTER)
            .then_some(row)
    }
}

async fn request(host: &Host, request: Value) -> Value {
    timeout(HOST_TIMEOUT, host.request(request))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(Value::Null)
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("apr_").is_some_and(|hex| {
        hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

#[derive(Serialize)]
struct Signal<'a> {
    schema: u8,
    hook: &'a str,
    approval: &'a str,
    consumed_at: u64,
}

fn write_ready(state: &Path, hook: &str, approval: &str, consumed_at: u64) -> io::Result<()> {
    let state = File::open(state)?;
    let hooks = private_directory(&state, "hooks")?;
    let ready = private_directory(&hooks, "ready")?;
    let doc = Signal {
        schema: 1,
        hook,
        approval,
        consumed_at,
    };
    atomic_json(&ready, ".ready.json.tmp", &format!("{hook}.json"), &doc)
}

fn parse_consumed_at_ms(raw: &str) -> Option<u64> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .and_then(|at| u64::try_from(at.timestamp_millis()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    #[test]
    fn consumed_at_reads_with_the_strict_rfc3339_profile_and_non_negative_millis() {
        for &(text, strict, _) in cases::TIMESTAMP_CASES {
            let expected =
                strict.and_then(|(s, n)| u64::try_from(s * 1000 + i64::from(n / 1_000_000)).ok());
            assert_eq!(parse_consumed_at_ms(text), expected, "case {text:?}");
        }
        for &(text, strict, _) in cases::LEAP_SECOND_CASES {
            let got = parse_consumed_at_ms(text);
            let Some((s, n)) = strict else {
                assert_eq!(got, None, "leap {text:?}");
                continue;
            };
            let clamped = u64::try_from(s * 1000 + 999).unwrap();
            let raw_ms = u64::try_from(s * 1000 + i64::from(n / 1_000_000)).unwrap();
            assert!(
                got == Some(clamped) || got == Some(raw_ms),
                "leap {text:?}: got {got:?}, expected {clamped} or {raw_ms}"
            );
        }
        for &(text, strict, _) in cases::FAR_CASES {
            let got = parse_consumed_at_ms(text);
            if let Some(ms) = got {
                let (s, n) = strict.expect("far case should not be accepted if strict is None");
                let clamped = u64::try_from(s * 1000 + 999).ok();
                let exact = u64::try_from(s * 1000 + i64::from(n / 1_000_000)).ok();
                assert!(
                    Some(ms) == exact || (n >= 1_000_000_000 && Some(ms) == clamped),
                    "far {text:?}: got {ms}"
                );
            }
        }
    }
}
