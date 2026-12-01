//! Removing a rule needs a single-use approval from a person.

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
    /// Ask for an approval of the removal of this rule. The digest binds it to the rule as
    /// stored, so a changed rule cannot be removed with an old approval.
    pub fn request(&self, rule: &Rule) -> io::Result<Value> {
        let digest = rule.digest()?;
        let approval = self.send(json!({
            "type": "approval.request",
            "kind": KIND,
            "subject": rule.subject(),
            "subject_sha256": digest,
            "purpose": rule.reason,
        }))?;
        check(&approval, rule, &digest, "pending")?;
        Ok(approval)
    }

    /// Use an approved request. Call this under the list lock.
    pub fn consume(&self, rule: &Rule, approval_id: &str) -> io::Result<Approval> {
        let digest = rule.digest()?;
        let approval = self.send(json!({
            "type": "approval.consume",
            "id": approval_id,
            "kind": KIND,
            "subject": rule.subject(),
            "subject_sha256": digest,
        }))?;
        check(&approval, rule, &digest, "consumed")?;
        if approval["id"] != approval_id {
            return Err(unexpected());
        }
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

    // Invocations run on the blocking pool, so waiting for the daemon here is safe.
    fn send(&self, request: Value) -> io::Result<Value> {
        let response = tokio::runtime::Handle::current().block_on(async {
            tokio::time::timeout(REQUEST_TIMEOUT, self.host.request(request)).await
        });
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
}

fn check(approval: &Value, rule: &Rule, digest: &str, state: &str) -> io::Result<()> {
    if approval["requester"] != REQUESTER
        || approval["kind"] != KIND
        || approval["subject"] != rule.subject()
        || approval["subject_sha256"] != digest
        || approval["state"] != state
        || !approval["id"].as_str().is_some_and(valid_id)
    {
        return Err(unexpected());
    }
    Ok(())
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
