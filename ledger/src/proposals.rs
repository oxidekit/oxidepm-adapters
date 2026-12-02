//! Human access to agent-filed ledger approvals.

use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_core::approval::{valid_id, Approval, ApprovalState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::approval;
use crate::evidence::{Evidence, EvidenceLink};
use crate::files::invalid;
use crate::lock::is_human;
use crate::proposal::{input, Proposal};
use crate::{Row, RowState, Store};

const KIND: &str = "ledger.move";
const HANDLER: &str = "ledger";

pub struct ProposalApprovals<'a> {
    pub actor: &'a ActorView,
    pub request: &'a dyn Fn(Value) -> io::Result<Value>,
}

#[derive(Serialize)]
pub struct ProposalPage {
    pub proposals: Vec<ProposalSummary>,
    pub next_offset: Option<u32>,
}

#[derive(Serialize)]
pub struct ProposalSummary {
    pub id: String,
    pub state: ApprovalState,
    pub subject: String,
    pub requester: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Serialize)]
pub struct ProposalPreview {
    pub approval: ProposalSummary,
    pub payload: Proposal,
    pub locked: Option<bool>,
    pub before: Option<Progress>,
    pub after: Option<Progress>,
    pub evidence_added: Vec<EvidenceLink>,
    pub refusal: Option<String>,
}

#[derive(Serialize)]
pub struct Progress {
    pub state: RowState,
    pub step: u8,
}

#[derive(Deserialize)]
struct ApprovalPage {
    approvals: Vec<Approval>,
    next_offset: Option<u32>,
}

impl ProposalApprovals<'_> {
    pub fn list(&self, offset: u32) -> io::Result<ProposalPage> {
        self.check_human()?;
        let response = (self.request)(json!({
            "type": "approval.list",
            "handled_by_me": true,
            "offset": offset,
        }))?;
        let page: ApprovalPage = serde_json::from_value(approval::expect(response, "approvals")?)?;
        Ok(ProposalPage {
            proposals: page
                .approvals
                .into_iter()
                .filter(is_proposal)
                .map(ProposalSummary::from)
                .collect(),
            next_offset: page.next_offset,
        })
    }

    pub fn show(&self, state: &Path, id: &str) -> io::Result<ProposalPreview> {
        self.check_human()?;
        let approval = self.get(id)?;
        let payload = Proposal::bound(&approval)?;
        let store = Store::open(state, &payload.ledger)?;
        let lock = store.lock(false, false)?;
        let ledger = lock.as_ref().map(|_| store.replay(false)).transpose()?;
        let target = ledger.as_ref().and_then(|ledger| {
            ledger
                .snapshot
                .rows
                .get(&payload.row)
                .map(|row| (&ledger.snapshot, row))
        });
        let mut preview = ProposalPreview {
            approval: approval.into(),
            payload,
            locked: None,
            before: None,
            after: None,
            evidence_added: Vec::new(),
            refusal: None,
        };
        if let Some((snapshot, row)) = target {
            preview.locked = Some(row.locked);
            preview.before = Some(Progress::from(row));
            preview.after = Some(Progress {
                state: preview.payload.movement.state.unwrap_or(row.state),
                step: preview.payload.movement.step.unwrap_or(row.steps),
            });
            match store.proposal_row(
                snapshot,
                &preview.payload,
                self.actor,
                &preview.approval.requester,
            ) {
                Ok(after) => {
                    for evidence in after.evidence.into_iter().skip(row.evidence.len()) {
                        if let Evidence::Link(link) = evidence {
                            preview.evidence_added.push(link);
                        }
                    }
                }
                Err(error) => preview.refusal = Some(error.to_string()),
            }
        } else {
            preview.refusal = Some(format!("no row with ID {:?}", preview.payload.row));
        }
        Ok(preview)
    }

    fn get(&self, id: &str) -> io::Result<Approval> {
        if !valid_id(id) {
            return Err(input("a valid approval ID is required"));
        }
        let response = (self.request)(json!({"type": "approval.show", "id": id}))?;
        let approval = decode_approval(response)?;
        if approval.id != id {
            return Err(invalid("unexpected approval ID"));
        }
        if !is_proposal(&approval) {
            return Err(input("no ledger move proposal with that approval ID"));
        }
        Ok(approval)
    }

    fn check_human(&self) -> io::Result<()> {
        if !is_human(Some(self.actor)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "only a human actor may inspect or accept ledger proposals",
            ));
        }
        Ok(())
    }
}

fn decode_approval(response: Value) -> io::Result<Approval> {
    let mut response = approval::expect(response, "approval")?;
    Ok(serde_json::from_value(response["approval"].take())?)
}

fn is_proposal(approval: &Approval) -> bool {
    approval.kind == KIND
        && approval.handler.as_deref() == Some(HANDLER)
        && approval.requester_via == "agent"
        && approval::actor_label(&approval.requester, "ai:")
}

impl From<Approval> for ProposalSummary {
    fn from(approval: Approval) -> Self {
        Self {
            id: approval.id,
            state: approval.state,
            subject: approval.subject,
            requester: approval.requester,
            expires_at: approval.expires_at,
        }
    }
}

impl From<&Row> for Progress {
    fn from(row: &Row) -> Self {
        Self {
            state: row.state,
            step: row.steps,
        }
    }
}
