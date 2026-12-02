//! Single-use approvals for artifact operations.

use std::io;
use std::time::Duration;

use oxidepm_adapter_sdk::Host;
use serde_json::{json, Value};

use crate::rules::Rule;
use crate::store::Approval;

pub const KIND: &str = "artifacts.protect.remove";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const REQUESTER: &str = "adapter:artifacts";

pub struct RemovalApprovals<'a> {
    pub host: &'a Host,
}

impl RemovalApprovals<'_> {
    /// Ask for an approval bound to the rule as stored.
    pub fn request(&self, rule: &Rule) -> io::Result<Value> {
        let digest = rule.digest()?;
        Binding {
            kind: KIND,
            subject: rule.subject(),
            digest: &digest,
        }
        .request(self.host, &rule.reason)
    }

    /// Use an approved request. Call this under the list lock.
    pub fn consume(&self, rule: &Rule, approval_id: &str) -> io::Result<Approval> {
        let digest = rule.digest()?;
        let approval = Binding {
            kind: KIND,
            subject: rule.subject(),
            digest: &digest,
        }
        .consume(self.host, approval_id)?;
        Ok(Approval {
            id: approval_id.into(),
            decider: crate::protect::actor_text(
                "human",
                approval["decider"]
                    .as_str()
                    .unwrap_or_default()
                    .trim_start_matches("human:"),
            ),
        })
    }
}

pub(crate) struct Binding<'a> {
    pub kind: &'a str,
    pub subject: String,
    pub digest: &'a str,
}

impl Binding<'_> {
    pub fn request(&self, host: &Host, purpose: &str) -> io::Result<Value> {
        let approval = send(
            host,
            json!({
                "type": "approval.request",
                "kind": self.kind,
                "subject": self.subject,
                "subject_sha256": self.digest,
                "purpose": purpose,
            }),
        )?;
        self.check(&approval, "pending", None)?;
        Ok(approval)
    }

    pub fn consume(&self, host: &Host, id: &str) -> io::Result<Value> {
        let approval = send(
            host,
            json!({
                "type": "approval.consume",
                "id": id,
                "kind": self.kind,
                "subject": self.subject,
                "subject_sha256": self.digest,
            }),
        )?;
        self.check(&approval, "consumed", Some(id))?;
        Ok(approval)
    }

    pub fn check_approved(&self, host: &Host, id: &str) -> io::Result<()> {
        let approval = send(host, json!({"type": "approval.show", "id": id}))?;
        self.check(&approval, "approved", Some(id))
    }

    fn check(&self, approval: &Value, state: &str, id: Option<&str>) -> io::Result<()> {
        if approval["requester"] != REQUESTER
            || approval["kind"] != self.kind
            || approval["subject"] != self.subject
            || approval["subject_sha256"] != self.digest
            || approval["state"] != state
            || !approval["id"].as_str().is_some_and(valid_id)
            || id.is_some_and(|id| approval["id"] != id)
        {
            return Err(unexpected());
        }
        Ok(())
    }
}

// Invocations run on the blocking pool, so waiting for the daemon here is safe.
fn send(host: &Host, request: Value) -> io::Result<Value> {
    let response = tokio::runtime::Handle::current()
        .block_on(async { tokio::time::timeout(REQUEST_TIMEOUT, host.request(request)).await });
    let response = response
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?
        .map_err(io::Error::other)?;
    match response["type"].as_str() {
        Some("approval") => Ok(response["approval"].clone()),
        Some("error") => Err(io::Error::other(format!(
            "{}: {}",
            response["code"].as_str().unwrap_or("approval denied"),
            response["message"]
                .as_str()
                .unwrap_or("approval request failed")
        ))),
        _ => Err(unexpected()),
    }
}

pub fn valid_id(id: &str) -> bool {
    id.strip_prefix("apr_").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn unexpected() -> io::Error {
    oxidepm_adapter_ledger::files::invalid("unexpected approval response")
}
