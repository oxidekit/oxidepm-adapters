//! Stage sign-off binds a ledger snapshot to a single-use approval.

use std::io;

use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_adapter_proto::text::is_sha256_hex;
use oxidepm_adapter_sdk::Host;
use oxidepm_core::approval::valid_id;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::approval::{self, actor_label};
use crate::deps::check_stage_closable;
use crate::files::invalid;
use crate::lock::is_human;
use crate::{Record, Snapshot, Store};

const KIND: &str = "ledger.stage_sign_off";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StageSignOff {
    pub stage: String,
    pub approval_id: String,
    pub subject_sha256: String,
    pub approved_by: String,
}

impl StageSignOff {
    pub(crate) fn validate(&self) -> io::Result<()> {
        if stage_label(&self.stage).is_err()
            || !valid_id(&self.approval_id)
            || !is_sha256_hex(&self.subject_sha256)
            || !actor_label(&self.approved_by, "human:")
        {
            return Err(invalid("invalid stage sign-off"));
        }
        Ok(())
    }
}

pub struct StageApprovals<'a> {
    pub host: &'a Host,
    pub actor: &'a ActorView,
    pub dry_run: bool,
}

impl StageApprovals<'_> {
    pub fn request(&self, store: &Store, stage: &str) -> io::Result<Value> {
        self.check_call()?;
        let binding = Binding::new(&store.name, stage, &store.read()?.snapshot)?;
        binding.check(
            self.send(json!({
                "type": "approval.request",
                "kind": KIND,
                "subject": binding.subject,
                "subject_sha256": binding.sha256,
                "purpose": "Record sign-off for the current rows in this ledger stage.",
            }))?,
            "pending",
        )
    }

    pub fn sign_off(&self, store: &Store, stage: &str, approval_id: &str) -> io::Result<Record> {
        self.check_call()?;
        if !valid_id(approval_id) {
            return Err(input("a valid approval ID is required"));
        }
        store.sign_off(|snapshot| {
            let binding = Binding::new(&store.name, stage, snapshot)?;
            let approval = binding.check(
                self.send(json!({
                    "type": "approval.consume",
                    "id": approval_id,
                    "kind": KIND,
                    "subject": binding.subject,
                    "subject_sha256": binding.sha256,
                }))?,
                "consumed",
            )?;
            if approval["id"] != approval_id {
                return Err(invalid("unexpected sign-off approval ID"));
            }
            let decider = approval["decider"].as_str().unwrap_or_default();
            Ok(StageSignOff {
                stage: stage.into(),
                approval_id: approval_id.into(),
                subject_sha256: binding.sha256,
                approved_by: decider.into(),
            })
        })
    }

    fn check_call(&self) -> io::Result<()> {
        if !is_human(Some(self.actor)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "only a human actor may request or record a stage sign-off",
            ));
        }
        if self.dry_run {
            return Err(input("stage approval commands require a live invocation"));
        }
        Ok(())
    }

    // Invocations run on the blocking pool. Keep the ledger lock across the bounded
    // consume request so the approved rows cannot change before the record is appended.
    fn send(&self, request: Value) -> io::Result<Value> {
        let response = approval::send(self.host, request)?;
        Ok(approval::expect(response, "approval")?["approval"].take())
    }
}

struct Binding {
    subject: String,
    sha256: String,
}

impl Binding {
    fn new(name: &str, stage: &str, snapshot: &Snapshot) -> io::Result<Self> {
        let label = stage_label(stage)?;
        let mut rows = snapshot
            .rows
            .values()
            .filter(|row| row.stage == stage)
            .peekable();
        if rows.peek().is_none() {
            return Err(input("the stage has no rows in this ledger"));
        }
        check_stage_closable(snapshot, stage)?;
        let mut hasher = Sha256::new();
        serde_json::to_writer(&mut hasher, &(name, stage, snapshot.road_version))?;
        for row in rows {
            hasher.update(b"\n");
            serde_json::to_writer(&mut hasher, row)?;
        }
        Ok(Self {
            subject: format!("{name} stage \"{label}\""),
            sha256: format!("{:x}", hasher.finalize()),
        })
    }

    fn check(&self, approval: Value, state: &str) -> io::Result<Value> {
        if approval["requester"] != "adapter:ledger"
            || approval["kind"] != KIND
            || approval["subject"] != self.subject
            || approval["subject_sha256"] != self.sha256
            || approval["state"] != state
            || !approval["id"].as_str().is_some_and(valid_id)
        {
            return Err(invalid("unexpected sign-off approval response"));
        }
        Ok(approval)
    }
}

fn stage_label(stage: &str) -> io::Result<String> {
    let label: String = stage
        .chars()
        .flat_map(char::escape_default)
        .take(161)
        .collect();
    if stage.trim().is_empty() || label.len() > 160 {
        return Err(input(
            "the stage name must contain 1 to 160 characters after escaping",
        ));
    }
    Ok(label)
}

fn input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
