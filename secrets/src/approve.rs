use std::collections::BTreeMap;
use std::time::Duration;

use oxidepm_core::approval::{Approval, ApprovalState};
use serde_json::{json, Value};

use crate::decide::{binding_digest, decide};
use crate::uses::{Batch, Grant, Uses};
use crate::{Error, Flow, Policy};

impl Flow<'_> {
    pub async fn show(&self, batch: &Batch, grant: &Grant) -> Result<Approval, Error> {
        let approval = self
            .approvals
            .show(&grant.id)
            .await
            .map_err(Error::from_approval)?;
        if !batch.matches(grant, &approval) {
            return Err(Error::Binding);
        }
        Ok(approval)
    }

    pub async fn check_approved(
        &self,
        uses: &mut Uses,
        batch_index: usize,
        grant_index: usize,
    ) -> Result<(), Error> {
        let batch = &uses.batches[batch_index];
        let grant = &batch.grants[grant_index];
        let approval = self.show(batch, grant).await?;
        let app = batch.target.app_info(self.host).await;
        let policy = Policy::load(self.state);
        if policy
            .as_ref()
            .ok()
            .and_then(|policy| binding_digest(policy, &batch.name, &batch.target))
            .as_ref()
            != Some(&batch.digest)
        {
            // All IDs in the batch share this policy binding.
            let batch = uses.batches.remove(batch_index);
            let id = &batch.grants[grant_index].id;
            self.record(
                uses,
                format!("policy changed: {} (approval {id})", batch.name),
            )
            .await?;
            for grant in &batch.grants {
                let _ = self.approvals.cancel(&grant.id).await;
            }
            return Err(Error::PolicyChanged);
        }
        if approval.state != ApprovalState::Approved {
            return Err(Error::NotApproved(approval.state));
        }
        decide(&policy?, &batch.name, None, &batch.target, app?.as_ref())?;
        Ok(())
    }

    pub async fn cancel(&self, uses: &mut Uses, id: &str) -> Result<Value, Error> {
        let result = self.cancel_grant(uses, id).await;
        if result.is_err() {
            self.record(
                uses,
                format!("cancel refused (approval {})", crate::audit_id(id)),
            )
            .await?;
        }
        result
    }

    async fn cancel_grant(&self, uses: &mut Uses, id: &str) -> Result<Value, Error> {
        let (batch_index, grant_index) = uses.locate(id)?;
        let batch = &uses.batches[batch_index];
        let approval = self.show(batch, &batch.grants[grant_index]).await?;
        if !matches!(
            approval.state,
            ApprovalState::Pending | ApprovalState::Approved
        ) {
            return Err(Error::NotApproved(approval.state));
        }
        let note = format!("cancelled {} (approval {id})", batch.name);
        uses.remove(batch_index, grant_index);
        self.record(uses, note).await?;
        // The inbox only cancels pending approvals. The durable revocation also
        // covers an already approved ID or an approval racing this cancellation.
        let inbox_state = if approval.state == ApprovalState::Pending {
            self.approvals
                .cancel(id)
                .await
                .ok()
                .map_or(approval.state, |row| row.state)
        } else {
            approval.state
        };
        Ok(json!({ "id": id, "state": "cancelled", "inbox_state": inbox_state }))
    }

    pub async fn status(&self, uses: &mut Uses, dry_run: bool) -> Result<Value, Error> {
        let policy = Policy::load(self.state)?;
        let mut approvals = BTreeMap::new();
        if !uses.batches.is_empty() {
            for state in [ApprovalState::Pending, ApprovalState::Approved] {
                self.list_active(state, &mut approvals).await?;
            }
        }
        let mut requests = Vec::new();
        let mut changed = false;
        for batch in &mut uses.batches {
            let grants = std::mem::take(&mut batch.grants);
            batch.grants = grants
                .into_iter()
                .filter(|grant| {
                    if let Some(approval) = approvals
                        .get(&grant.id)
                        .filter(|approval| batch.matches(grant, approval))
                    {
                        requests.push(json!({
                            "id": grant.id,
                            "name": batch.name,
                            "target": batch.target.label(),
                            "state": approval.state,
                            "expires_at": grant.expires,
                        }));
                        true
                    } else {
                        changed |= !grant.claiming;
                        grant.claiming
                    }
                })
                .collect();
        }
        uses.batches.retain(|batch| !batch.grants.is_empty());
        if changed && !dry_run {
            uses.save(self.state)?;
        }
        Ok(
            json!({ "policy_sha256": policy.digest(), "entries": policy.count(), "requests": requests }),
        )
    }

    async fn list_active(
        &self,
        state: ApprovalState,
        approvals: &mut BTreeMap<String, Approval>,
    ) -> Result<(), Error> {
        let mut offset = 0;
        loop {
            let mut response = tokio::time::timeout(
                Duration::from_secs(10),
                self.host.request(json!({
                    "type": "approval.list",
                    "state": state,
                    "offset": offset,
                })),
            )
            .await
            .map_err(|_| Error::ApprovalUnavailable)?
            .map_err(|_| Error::ApprovalUnavailable)?;
            if response["type"] != "approvals" {
                return Err(Error::ApprovalUnavailable);
            }
            let page: Vec<Approval> = serde_json::from_value(response["approvals"].take())
                .map_err(|_| Error::ApprovalUnavailable)?;
            for approval in page {
                approvals.insert(approval.id.clone(), approval);
            }
            let Some(next) = response["next_offset"].as_u64() else {
                return Ok(());
            };
            if next <= offset || next > 1024 {
                return Err(Error::ApprovalUnavailable);
            }
            offset = next;
        }
    }
}
