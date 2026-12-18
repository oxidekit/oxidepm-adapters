use std::{path::Path, time::Duration};

use oxidepm_time::Timestamp;
use oxidepm_adapter_kit::{
    approval::ApprovalClient, audit::audit_note, scrub::clean_line, state::StateDir,
};
use oxidepm_adapter_sdk::Host;
use oxidepm_core::approval::{Approval, ApprovalState};
use serde_json::{json, Value};

use crate::{
    generated::Generated,
    receipt::{Checked, Receipt},
    rule::{Config, Rules},
    Fault, INVALID_NOTE,
};

const KIND: &str = "privilege.rules";
const TTL_SECS: u64 = 600;
const APPROVAL_REQUIRED: Fault = (
    "approval_required",
    "An approved, unexpired and unused privilege rule request is required.",
);
const APPROVAL_UNAVAILABLE: Fault = (
    "approval_unavailable",
    "The daemon did not confirm this adapter's approval operation.",
);
pub(crate) const CHANGED_RULES: Fault = (
    "changed_rules",
    "The current rule file does not match this approval. Request approval for the current rules.",
);

pub(crate) async fn note(host: &Host, event: &str, count: usize, digest: Option<&str>) {
    let prefix = digest.and_then(|digest| digest.get(..12)).unwrap_or("-");
    let text = format!("Privilege rules {event}. Rules: {count}. SHA-256: {prefix}.");
    let _ = tokio::time::timeout(Duration::from_secs(2), audit_note(host, &text)).await;
}

pub(crate) async fn request(
    host: &Host,
    state: &StateDir,
    state_path: &Path,
    generated: Generated,
    purpose: &str,
) -> Result<Value, Fault> {
    if purpose.trim().is_empty() || clean_line(purpose, 256) != purpose {
        return Err(INVALID_NOTE);
    }
    let path = state_path.join(generated.save(state, state_path)?);
    let approval = ApprovalClient::new(host, "privilege-rules")
        .request(
            KIND,
            &generated.subject(),
            purpose,
            &generated.digest,
            TTL_SECS,
        )
        .await;
    let event = if approval.is_ok() {
        "request"
    } else {
        "request failed"
    };
    note(
        host,
        event,
        generated.rule_expiries.len(),
        Some(&generated.digest),
    )
    .await;
    let approval = approval.map_err(|_| APPROVAL_UNAVAILABLE)?;
    Ok(json!({
        "id": approval.id,
        "path": path,
        "sha256": generated.digest,
        "rules": generated.rule_expiries.len(),
        "expires_at": approval.expires_at,
        "instructions": format!(
            "Approval {} for {} (SHA-256 {})\noxidepm approvals approve {}\noxidepm privilege-rules check {}",
            approval.id, generated.subject(), generated.digest, approval.id, approval.id,
        ),
    }))
}

pub(crate) async fn check(
    host: &Host,
    state: &StateDir,
    state_path: &Path,
    id: &str,
    now: Timestamp,
) -> Result<Value, Fault> {
    let client = ApprovalClient::new(host, "privilege-rules");
    let mut count = 0;
    let mut digest = None;
    let result = async {
        let approval = client.show(id).await.map_err(|_| APPROVAL_UNAVAILABLE)?;
        let approval_digest = approval
            .subject_sha256
            .as_deref()
            .ok_or(APPROVAL_UNAVAILABLE)?;
        digest = Some(approval_digest.to_owned());
        if approval.kind != KIND
            || approval.expires_at <= now.into()
            || !matches!(
                approval.state,
                ApprovalState::Approved | ApprovalState::Pending
            )
        {
            return Err(APPROVAL_REQUIRED);
        }
        let generated = Config::load(state).and_then(|config| {
            let rules = Rules::load(state)?;
            Generated::new(&config, &rules, now, true)
        });
        count = generated
            .as_ref()
            .map_or(0, |generated| generated.rule_expiries.len());
        let verification = generated
            .as_ref()
            .map_err(|error| *error)
            .and_then(|generated| {
                if generated.digest != approval_digest || generated.subject() != approval.subject {
                    return Err(CHANGED_RULES);
                }
                generated.verify_saved(state_path)
            });
        if approval.state == ApprovalState::Pending {
            return match verification {
                Ok(()) => Err(APPROVAL_REQUIRED),
                Err(error) => {
                    client.cancel(id).await.map_err(|_| APPROVAL_UNAVAILABLE)?;
                    Err(error)
                }
            };
        }
        // Core only cancels pending requests. Claim an invalidated approved request
        // with its original binding so it cannot be used after a later regeneration.
        consume(
            host,
            &client,
            &approval,
            approval_digest,
            count,
            verification.is_ok(),
        )
        .await?;
        verification?;
        let generated = generated?;
        let mut receipt = Receipt::load(state)?;
        let path = generated.save_checked(state_path)?;
        let instructions = generated.instructions(&path)?;
        let mut result = generated.metadata(&path);
        result["validation"] = json!("checked");
        result["instructions"] = json!(instructions);
        let snapshot = generated.snapshot();
        receipt.generated = Some(snapshot.clone());
        receipt.checked = Some(Checked { snapshot, at: now });
        receipt.save(state)?;
        Ok(result)
    }
    .await;
    let event = if result.is_ok() {
        "check ok"
    } else {
        "check failed"
    };
    note(host, event, count, digest.as_deref()).await;
    result
}

async fn consume(
    host: &Host,
    client: &ApprovalClient<'_>,
    approval: &Approval,
    digest: &str,
    count: usize,
    verified: bool,
) -> Result<(), Fault> {
    let consumed = client
        .consume(&approval.id, KIND, &approval.subject, digest)
        .await;
    let event = match (consumed.is_ok(), verified) {
        (true, true) => "consume",
        (true, false) => "consume invalidated",
        (false, _) => "consume failed",
    };
    note(host, event, count, Some(digest)).await;
    consumed.map(|_| ()).map_err(|_| APPROVAL_UNAVAILABLE)
}
