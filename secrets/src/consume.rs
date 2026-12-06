use oxidepm_core::approval::ApprovalState;
use serde_json::{json, Value};

use crate::decide::KIND;
use crate::uses::Uses;
use crate::{Error, Flow};

impl Flow<'_> {
    pub async fn consume_once(&self, uses: &mut Uses, id: &str) -> Result<Value, Error> {
        let result = self.claim(uses, id).await;
        if result
            .as_ref()
            .is_err_and(|error| !matches!(error, Error::UsesFile | Error::PolicyChanged))
        {
            self.record(
                uses,
                format!("use refused (approval {})", crate::audit_id(id)),
            )
            .await?;
        }
        result
    }

    async fn claim(&self, uses: &mut Uses, id: &str) -> Result<Value, Error> {
        let (batch_index, grant_index) = uses.locate(id)?;
        if uses.batches[batch_index]
            .grants
            .iter()
            .any(|grant| grant.claiming && grant.id != id)
        {
            return Err(Error::ClaimInProgress);
        }
        self.check_approved(uses, batch_index, grant_index).await?;
        uses.batches[batch_index].grants[grant_index].claiming = true;
        uses.save(self.state)?;
        let batch = &uses.batches[batch_index];
        self.approvals
            .consume(id, KIND, &batch.subject(), &batch.digest)
            .await
            .map_err(Error::from_approval)?;
        self.record_claim(uses, batch_index, grant_index).await
    }

    async fn record_claim(
        &self,
        uses: &mut Uses,
        batch_index: usize,
        grant_index: usize,
    ) -> Result<Value, Error> {
        let batch = &mut uses.batches[batch_index];
        let id = batch.grants[grant_index].id.clone();
        batch.used += 1;
        let note = format!(
            "used {} by {} (approval {id}, use {} of {})",
            batch.name,
            batch.target.label(),
            batch.used,
            batch.total
        );
        let result = json!({
            "id": id, "name": batch.name, "target": batch.target.label(),
            "state": "consumed", "use": batch.used, "total": batch.total,
        });
        uses.remove(batch_index, grant_index);
        self.record(uses, note).await?;
        Ok(result)
    }

    pub async fn reconcile_claims(&self, uses: &mut Uses) -> Result<(), Error> {
        // A restart can occur after the core consumes but before this adapter
        // records the use. The durable intent lets us recover the count once.
        let claiming: Vec<_> = uses
            .batches
            .iter()
            .flat_map(|batch| &batch.grants)
            .filter(|grant| grant.claiming)
            .map(|grant| grant.id.clone())
            .collect();
        for id in claiming {
            let (batch_index, grant_index) = uses.locate(&id)?;
            let batch = &uses.batches[batch_index];
            let approval = self.show(batch, &batch.grants[grant_index]).await?;
            match approval.state {
                ApprovalState::Consumed => {
                    self.record_claim(uses, batch_index, grant_index).await?;
                }
                ApprovalState::Approved => {}
                _ => {
                    uses.remove(batch_index, grant_index);
                    uses.save(self.state)?;
                }
            }
        }
        Ok(())
    }
}
