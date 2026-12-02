//! Requests and single-use approvals over the adapter host channel.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use oxidepm_adapter_proto::codes::rpc;
use oxidepm_adapter_sdk::{Host, HostError};
use oxidepm_core::approval::{sanitize_text, valid_id, Approval, ApprovalState};
use serde_json::{json, Value};
use tokio::time;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
// Character limits of the approval request wire format.
const SUBJECT_MAX_CHARS: usize = 256;
const PURPOSE_MAX_CHARS: usize = 512;

#[derive(Debug, Clone)]
pub struct ApprovalSubject {
    kind: String,
    subject: String,
    digest: Option<String>,
}

impl ApprovalSubject {
    pub fn new(kind: &str, subject: &str, digest: Option<String>) -> Self {
        Self {
            kind: kind.to_owned(),
            subject: sanitize_text(subject)
                .chars()
                .take(SUBJECT_MAX_CHARS)
                .collect(),
            digest: digest.map(|digest| digest.to_ascii_lowercase()),
        }
    }

    pub fn matches(&self, approval: &Approval) -> bool {
        self.kind == approval.kind
            && self.subject == approval.subject
            && self.digest == approval.subject_sha256
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalError {
    NotFound,
    Pending,
    Expired,
    Denied,
    Cancelled,
    Used,
    Conflict,
    Invalid,
    RateLimited,
    Unsupported,
    Unavailable,
    AuditUnavailable,
}

impl ApprovalError {
    pub fn require_approved(state: ApprovalState) -> Result<(), Self> {
        Err(match state {
            ApprovalState::Approved => return Ok(()),
            ApprovalState::Pending => Self::Pending,
            ApprovalState::Expired => Self::Expired,
            ApprovalState::Denied => Self::Denied,
            ApprovalState::Cancelled => Self::Cancelled,
            ApprovalState::Consumed => Self::Used,
        })
    }

    fn from_code(code: &str) -> Self {
        match code {
            "E_APPROVAL_NOT_FOUND" => Self::NotFound,
            "E_APPROVAL_EXPIRED" => Self::Expired,
            "E_APPROVAL_CONFLICT" => Self::Conflict,
            "E_INVALID_SPEC" => Self::Invalid,
            "E_POLICY_DENIED" => Self::Denied,
            "E_RATE_LIMITED" => Self::RateLimited,
            "E_UNSUPPORTED" => Self::Unsupported,
            _ => Self::Unavailable,
        }
    }

    fn from_host(error: HostError) -> Self {
        match error {
            HostError::Refused(error)
                if error.code == rpc::METHOD_NOT_FOUND
                    || (error.code == rpc::INVALID_PARAMS
                        && error.message.contains("unknown variant")
                        && error.message.contains("approval.")) =>
            {
                Self::Unsupported
            }
            HostError::Refused(error) => Self::from_code(error.name().unwrap_or_default()),
            HostError::Gone => Self::Unavailable,
        }
    }
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound => "E_GUARD_APPROVAL_NOT_FOUND: approval not found",
            Self::Pending => "E_GUARD_APPROVAL_PENDING: approval is still pending",
            Self::Expired => "E_GUARD_APPROVAL_EXPIRED: approval has expired",
            Self::Denied => "E_GUARD_APPROVAL_DENIED: approval was denied",
            Self::Cancelled => "E_GUARD_APPROVAL_CANCELLED: approval was cancelled",
            Self::Used => "E_GUARD_APPROVAL_USED: approval was already used",
            Self::Conflict => "E_GUARD_APPROVAL_CONFLICT: approval does not match the action",
            Self::Invalid => "E_GUARD_APPROVAL_INVALID: the daemon rejected the approval input",
            Self::RateLimited => "E_GUARD_APPROVAL_RATE_LIMITED: approval requests are rate limited",
            Self::Unsupported => "E_GUARD_APPROVAL_UNSUPPORTED: this daemon does not support approvals",
            Self::Unavailable => "E_GUARD_APPROVAL_UNAVAILABLE: could not reach the approval inbox or read its response",
            Self::AuditUnavailable => "E_GUARD_APPROVAL_AUDIT_UNAVAILABLE: could not send the approval audit note",
        })
    }
}

impl std::error::Error for ApprovalError {}

#[async_trait]
pub trait ApprovalHost: Sync {
    async fn request(&self, frame: Value) -> Result<Value, HostError>;
    async fn audit_note(&self, note: String) -> Result<(), HostError>;
}

#[async_trait]
impl ApprovalHost for Host {
    async fn request(&self, frame: Value) -> Result<Value, HostError> {
        Host::request(self, frame).await
    }

    async fn audit_note(&self, note: String) -> Result<(), HostError> {
        Host::audit_note(self, note).await
    }
}

pub struct ApprovalLink<H = Host> {
    host: H,
}

impl<H: ApprovalHost> ApprovalLink<H> {
    pub fn new(host: H) -> Self {
        Self { host }
    }

    pub async fn request(
        &self,
        binding: &ApprovalSubject,
        purpose: &str,
        ttl_secs: u64,
    ) -> Result<Approval, ApprovalError> {
        let purpose: String = sanitize_text(purpose)
            .chars()
            .take(PURPOSE_MAX_CHARS)
            .collect();
        if purpose.trim().is_empty() {
            return Err(ApprovalError::Invalid);
        }
        let approval = self
            .call(json!({
                "type": "approval.request",
                "kind": binding.kind,
                "subject": binding.subject,
                "subject_sha256": binding.digest,
                "purpose": purpose,
                "ttl_secs": ttl_secs,
            }))
            .await?;
        if !binding.matches(&approval) || approval.state != ApprovalState::Pending {
            return Err(ApprovalError::Conflict);
        }
        if let Err(error) = self.note(&approval, "requested").await {
            let _ = self.cancel(&approval.id).await;
            return Err(error);
        }
        Ok(approval)
    }

    pub async fn show(&self, id: &str) -> Result<Approval, ApprovalError> {
        self.for_id(json!({"type":"approval.show","id":id}), id)
            .await
    }

    pub async fn consume(
        &self,
        id: &str,
        binding: &ApprovalSubject,
    ) -> Result<Approval, ApprovalError> {
        let approval = self
            .for_id(
                json!({
                    "type": "approval.consume",
                    "id": id,
                    "kind": binding.kind,
                    "subject": binding.subject,
                    "subject_sha256": binding.digest,
                }),
                id,
            )
            .await?;
        if approval.state != ApprovalState::Consumed || !binding.matches(&approval) {
            return Err(ApprovalError::Conflict);
        }
        Ok(approval)
    }

    pub async fn cancel(&self, id: &str) -> Result<(), ApprovalError> {
        let approval = self
            .for_id(json!({"type":"approval.cancel","id":id}), id)
            .await?;
        if approval.state != ApprovalState::Cancelled {
            return Err(ApprovalError::Conflict);
        }
        Ok(())
    }

    pub async fn note_decision(&self, approval: &Approval) -> Result<(), ApprovalError> {
        self.note(approval, approval.state.as_str()).await
    }

    pub async fn note_use(&self, approval: &Approval) -> Result<(), ApprovalError> {
        self.note(approval, "used").await
    }

    async fn note(&self, approval: &Approval, action: &str) -> Result<(), ApprovalError> {
        let note = format!("Guard approval {} {} {action}", approval.kind, approval.id);
        time::timeout(REQUEST_TIMEOUT, self.host.audit_note(note))
            .await
            .map_err(|_| ApprovalError::AuditUnavailable)?
            .map_err(|error| match ApprovalError::from_host(error) {
                ApprovalError::RateLimited => ApprovalError::RateLimited,
                _ => ApprovalError::AuditUnavailable,
            })
    }

    async fn for_id(&self, frame: Value, id: &str) -> Result<Approval, ApprovalError> {
        if !valid_id(id) {
            return Err(ApprovalError::NotFound);
        }
        let approval = self.call(frame).await?;
        if approval.id != id {
            return Err(ApprovalError::Conflict);
        }
        Ok(approval)
    }

    async fn call(&self, frame: Value) -> Result<Approval, ApprovalError> {
        let mut reply = time::timeout(REQUEST_TIMEOUT, self.host.request(frame))
            .await
            .map_err(|_| ApprovalError::Unavailable)?
            .map_err(ApprovalError::from_host)?;
        match reply["type"].as_str() {
            Some("error") => Err(ApprovalError::from_code(
                reply["code"].as_str().unwrap_or_default(),
            )),
            Some("approval") => {
                let approval: Approval = serde_json::from_value(reply["approval"].take())
                    .map_err(|_| ApprovalError::Unavailable)?;
                if !valid_id(&approval.id) {
                    return Err(ApprovalError::Unavailable);
                }
                Ok(approval)
            }
            _ => Err(ApprovalError::Unavailable),
        }
    }
}

#[cfg(test)]
mod tests {
    use oxidepm_adapter_proto::frame::ErrorObject;

    use super::*;

    struct OlderHost;

    #[async_trait]
    impl ApprovalHost for OlderHost {
        async fn request(&self, frame: Value) -> Result<Value, HostError> {
            assert_eq!(frame["type"], "approval.request");
            assert_eq!(frame["purpose"], format!("Run {}", "é".repeat(508)));
            Err(HostError::Refused(ErrorObject::new(
                rpc::INVALID_PARAMS,
                "host.request: not a request: unknown variant `approval.request`, expected one of `status`, `list`",
            )))
        }

        async fn audit_note(&self, _: String) -> Result<(), HostError> {
            panic!("a refused approval request cannot be audited as created");
        }
    }

    #[tokio::test]
    async fn refuses_to_request_an_approval_from_an_older_daemon() {
        let subject = ApprovalSubject::new("job.start", "start the job", None);
        let purpose = format!("Run \u{2068}\n{}", "é".repeat(600));
        let result = ApprovalLink::new(OlderHost)
            .request(&subject, &purpose, 600)
            .await;
        assert_eq!(result.unwrap_err(), ApprovalError::Unsupported);
    }

    #[test]
    fn bounds_and_cleans_an_approval_subject() {
        let raw = format!("first\u{202e}\n{}", "é".repeat(300));
        let subject = ApprovalSubject::new("job.start", &raw, None);
        assert_eq!(subject.subject, format!("first{}", "é".repeat(251)));
    }

    #[tokio::test]
    async fn refuses_a_purpose_that_is_empty_at_the_wire_limit() {
        let subject = ApprovalSubject::new("job.start", "start the job", None);
        let purpose = format!("{}Run the job", " ".repeat(PURPOSE_MAX_CHARS));
        let result = ApprovalLink::new(OlderHost)
            .request(&subject, &purpose, 600)
            .await;
        assert_eq!(result.unwrap_err(), ApprovalError::Invalid);
    }
}
