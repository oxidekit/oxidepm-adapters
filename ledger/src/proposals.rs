//! Human access to agent-filed ledger approvals.

use std::io;
use std::path::Path;

use oxidepm_time::Timestamp;
use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_core::approval::{sanitize_text, valid_id, Approval, ApprovalState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::approval;
use crate::evidence::{Evidence, EvidenceLink};
use crate::files::invalid;
use crate::lock::is_human;
use crate::proposal::{input, Proposal};
use crate::proposal_history::{AppliedProposal, ProposalHistory, ProposalRecord};
use crate::{Operation, Record, Row, RowState, Store};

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
    pub expires_at: Timestamp,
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

#[derive(Serialize)]
pub struct AcceptedProposal {
    pub record: Record,
    pub proposal_record: ProposalRecord,
    pub already_applied: bool,
    pub warning: Option<String>,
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

    pub fn accept(&self, state: &Path, id: &str, dry_run: bool) -> io::Result<AcceptedProposal> {
        self.check_human()?;
        if dry_run {
            return Err(input("accepting a proposal requires a live invocation"));
        }
        let approval = self.get(id)?;
        if !matches!(
            approval.state,
            ApprovalState::Approved | ApprovalState::Consumed | ApprovalState::Expired
        ) {
            return Err(expected_approved(approval.state));
        }
        let proposal = Proposal::bound(&approval)?;
        let store = Store::open(state, &proposal.ledger)?;
        let _lock = store
            .lock(false, true)?
            .ok_or_else(|| invalid(format!("no row with ID {:?}", proposal.row)))?;
        let mut ledger = store.replay(true)?;
        let applied = ledger.applied_proposal(id);
        let already_applied = applied.is_some();
        let (record, proposal_record) = if let Some((row, history)) = applied {
            if !history.entry.matches(&approval) {
                return Err(invalid(
                    "already applied proposal does not match its approval",
                ));
            }
            (row.clone(), history.clone())
        } else {
            if approval.state != ApprovalState::Approved {
                return Err(expected_approved(approval.state));
            }
            let after =
                store.proposal_row(&ledger.snapshot, &proposal, self.actor, &approval.requester)?;
            let at = after.updated_at;
            let before = ledger.snapshot.rows.get(&proposal.row).cloned();
            let row =
                ledger.row_record(Operation::Set, proposal.row, before, Some(after), None, at)?;
            let history = AppliedProposal::record(&approval, &row)?;
            (row, history)
        };

        // Lock acquisition and row validation can take time. Check the state again
        // before the durable write and keep the lock through the consume attempt.
        let current = self.get(id)?;
        if !same_binding(&approval, &current) {
            return Err(invalid(
                "proposal approval changed while preparing the move",
            ));
        }
        if current.state != ApprovalState::Approved {
            if already_applied {
                return Err(io::Error::other(format!(
                    "proposal {id} was already applied. Approval is {}",
                    current.state.as_str()
                )));
            }
            return Err(expected_approved(current.state));
        }
        if !already_applied {
            let at = record
                .entry
                .after
                .as_ref()
                .expect("proposal row")
                .updated_at;
            ProposalHistory::stage(&store.dir, &proposal_record)?;
            store.append(&mut ledger, &record, at)?;
        }
        let warning = self.consume(&current).err().map(|error| {
            let detail = sanitize_text(&error.to_string());
            format!(
                "Warning: Could not confirm consumption of approval {id}. {}",
                &detail[..detail.floor_char_boundary(512)]
            )
        });
        Ok(AcceptedProposal {
            record,
            proposal_record,
            already_applied,
            warning,
        })
    }

    fn consume(&self, approval: &Approval) -> io::Result<()> {
        let response = (self.request)(json!({
            "type": "approval.consume",
            "id": approval.id,
            "kind": KIND,
            "subject": approval.subject,
            "subject_sha256": approval.subject_sha256,
        }))?;
        let consumed = decode_approval(response)?;
        if consumed.state != ApprovalState::Consumed || !same_binding(approval, &consumed) {
            return Err(invalid("unexpected proposal consume response"));
        }
        Ok(())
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

fn expected_approved(state: ApprovalState) -> io::Error {
    input(format!("approval is {}. Expected approved", state.as_str()))
}

fn same_binding(first: &Approval, second: &Approval) -> bool {
    first.id == second.id
        && first.kind == second.kind
        && first.handler == second.handler
        && first.requester == second.requester
        && first.requester_via == second.requester_via
        && first.subject == second.subject
        && first.subject_sha256 == second.subject_sha256
        && first.payload == second.payload
        && first.decider == second.decider
}

impl From<Approval> for ProposalSummary {
    fn from(approval: Approval) -> Self {
        Self {
            id: approval.id,
            state: approval.state,
            subject: approval.subject,
            requester: approval.requester,
            expires_at: Timestamp::try_from(approval.expires_at).unwrap_or(Timestamp::MAX),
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
