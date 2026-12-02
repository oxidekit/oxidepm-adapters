//! Request and claim single-use approvals for an exact plan.

use std::io;
use std::time::Duration;

use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_adapter_sdk::Host;
use serde_json::{json, Value};

use crate::plan::{check_kind, clean_text, Plan};

pub trait HostCall {
    fn request(&self, request: Value) -> io::Result<Value>;
}

impl HostCall for Host {
    /// Use from a blocking verb task on the adapter's Tokio runtime.
    fn request(&self, request: Value) -> io::Result<Value> {
        tokio::runtime::Handle::try_current()
            .map_err(io::Error::other)?
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(10), Host::request(self, request)).await
            })
            .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?
            .map_err(io::Error::other)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Approval {
    pub id: String,
    pub decider: String,
}

pub struct Gate<'a> {
    pub host: &'a dyn HostCall,
    pub adapter: &'a str,
    pub actor: &'a ActorView,
    pub dry_run: bool,
}

impl Gate<'_> {
    /// Return the pending approval object, including its ID for the person to approve.
    pub fn request(&self, plan: &Plan, purpose: &str) -> io::Result<Value> {
        self.check_call(plan)?;
        let subject = plan.clean_subject();
        let digest = plan.digest();
        let approval = self.send(json!({
            "type": "approval.request",
            "kind": plan.kind,
            "subject": subject,
            "subject_sha256": digest,
            "purpose": clean_text(purpose, 512),
            "ttl_secs": 600,
        }))?;
        if approval["requester"] != format!("adapter:{}", self.adapter)
            || approval["kind"] != plan.kind
            || approval["subject"] != subject
            || approval["subject_sha256"] != digest
            || approval["state"] != "pending"
            || !approval["id"].as_str().is_some_and(valid_id)
        {
            return Err(unexpected_approval());
        }
        Ok(approval)
    }

    /// Claim the approval immediately before executing the plan.
    pub fn consume(&self, plan: &Plan, id: &str) -> io::Result<Approval> {
        self.check_call(plan)?;
        if !valid_id(id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a valid approval ID is required",
            ));
        }
        let approval = self.send(json!({
            "type": "approval.consume",
            "id": id,
            "kind": plan.kind,
            "subject": plan.clean_subject(),
            "subject_sha256": plan.digest(),
        }))?;
        if approval["id"] != id || approval["state"] != "consumed" {
            return Err(unexpected_approval());
        }
        let decider = approval["decider"]
            .as_str()
            .filter(|actor| !actor.is_empty())
            .ok_or_else(unexpected_approval)?;
        Ok(Approval {
            id: id.into(),
            decider: decider.into(),
        })
    }

    fn check_call(&self, plan: &Plan) -> io::Result<()> {
        if self.actor.class != "human" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "only a person may do this",
            ));
        }
        if self.dry_run {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "approval commands require a live invocation",
            ));
        }
        check_kind(&plan.kind)
    }

    fn send(&self, request: Value) -> io::Result<Value> {
        let mut response = self.host.request(request)?;
        match response["type"].as_str() {
            Some("approval") => Ok(response["approval"].take()),
            Some("error") => Err(io::Error::other(format!(
                "{}: {}",
                response["code"].as_str().unwrap_or("approval denied"),
                response["message"]
                    .as_str()
                    .unwrap_or("approval request failed")
            ))),
            _ => Err(unexpected_approval()),
        }
    }
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("apr_").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn unexpected_approval() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unexpected approval response")
}
