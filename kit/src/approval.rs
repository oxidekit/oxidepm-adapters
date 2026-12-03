use std::fmt;
use std::time::Duration;

use oxidepm_adapter_proto::text::is_sha256_hex;
use oxidepm_adapter_sdk::{Host, HostError};
use oxidepm_core::approval::{valid_id, Approval, ApprovalState};
use serde_json::{json, Value};

use crate::scrub::clean_line;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Join an adapter namespace and action into a lowercase approval kind.
pub fn kind(namespace: &str, action: &str) -> String {
    format!("{namespace}.{action}").to_ascii_lowercase()
}

#[derive(Debug)]
pub enum ApprovalError {
    InvalidInput(&'static str),
    TimedOut,
    Host(HostError),
    Daemon { code: String },
    UnexpectedResponse,
}

impl ApprovalError {
    /// The stable error code of a refused approval operation.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Daemon { code } => Some(code),
            Self::Host(HostError::Refused(error)) => error.name(),
            _ => None,
        }
    }
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(message) => f.write_str(message),
            Self::TimedOut => f.write_str("approval request timed out"),
            Self::Daemon { code } => write!(f, "approval request failed ({code})"),
            Self::Host(_) => f.write_str("approval host request failed"),
            Self::UnexpectedResponse => f.write_str("unexpected approval response"),
        }
    }
}

impl std::error::Error for ApprovalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Host(error) => Some(error),
            _ => None,
        }
    }
}

/// Send digest-bound approval requests as this adapter.
pub struct ApprovalClient<'a> {
    host: &'a Host,
    requester: String,
}

impl<'a> ApprovalClient<'a> {
    pub fn new(host: &'a Host, adapter_name: &str) -> Self {
        Self {
            host,
            requester: format!("adapter:{adapter_name}"),
        }
    }

    /// Request approval for one action. Use a lowercase SHA-256 digest of the action's bytes.
    /// The subject and purpose are visible to the person deciding the request.
    pub async fn request(
        &self,
        kind: &str,
        subject: &str,
        purpose: &str,
        digest: &str,
        ttl_secs: u64,
    ) -> Result<Approval, ApprovalError> {
        let binding = Binding::new(kind, subject, digest)?;
        self.send(
            json!({
                "type": "approval.request",
                "kind": kind,
                "subject": subject,
                "purpose": purpose,
                "subject_sha256": digest,
                "ttl_secs": ttl_secs,
            }),
            None,
            Some(binding),
            Some(ApprovalState::Pending),
        )
        .await
    }

    /// Read an approval owned by this adapter. An action still needs a bound consume.
    pub async fn show(&self, id: &str) -> Result<Approval, ApprovalError> {
        check_id(id)?;
        self.send(
            json!({"type": "approval.show", "id": id}),
            Some(id),
            None,
            None,
        )
        .await
    }

    /// Claim an approved action once, immediately before performing it.
    pub async fn consume(
        &self,
        id: &str,
        kind: &str,
        subject: &str,
        digest: &str,
    ) -> Result<Approval, ApprovalError> {
        check_id(id)?;
        let binding = Binding::new(kind, subject, digest)?;
        self.send(
            json!({
                "type": "approval.consume",
                "id": id,
                "kind": kind,
                "subject": subject,
                "subject_sha256": digest,
            }),
            Some(id),
            Some(binding),
            Some(ApprovalState::Consumed),
        )
        .await
    }

    /// Cancel a pending approval owned by this adapter.
    pub async fn cancel(&self, id: &str) -> Result<Approval, ApprovalError> {
        check_id(id)?;
        self.send(
            json!({"type": "approval.cancel", "id": id}),
            Some(id),
            None,
            Some(ApprovalState::Cancelled),
        )
        .await
    }

    async fn send(
        &self,
        request: Value,
        id: Option<&str>,
        binding: Option<Binding<'_>>,
        state: Option<ApprovalState>,
    ) -> Result<Approval, ApprovalError> {
        let response = tokio::time::timeout(REQUEST_TIMEOUT, self.host.request(request))
            .await
            .map_err(|_| ApprovalError::TimedOut)?
            .map_err(ApprovalError::Host)?;
        check_response(response, &self.requester, id, binding, state)
    }
}

#[derive(Clone, Copy)]
struct Binding<'a> {
    kind: &'a str,
    subject: &'a str,
    digest: &'a str,
}

impl<'a> Binding<'a> {
    fn new(kind: &'a str, subject: &'a str, digest: &'a str) -> Result<Self, ApprovalError> {
        if !valid_kind(kind) {
            return Err(ApprovalError::InvalidInput(
                "expected a lowercase namespaced approval kind",
            ));
        }
        if subject.trim().is_empty() || subject.trim() == "*" || clean_line(subject, 256) != subject
        {
            return Err(ApprovalError::InvalidInput(
                "expected a single approval subject of up to 256 characters",
            ));
        }
        if !is_sha256_hex(digest) {
            return Err(ApprovalError::InvalidInput(
                "expected a lowercase SHA-256 digest",
            ));
        }
        Ok(Self {
            kind,
            subject,
            digest,
        })
    }

    fn matches(self, approval: &Approval) -> bool {
        approval.kind == self.kind
            && approval.subject == self.subject
            && approval.subject_sha256.as_deref() == Some(self.digest)
    }
}

fn valid_kind(kind: &str) -> bool {
    kind.len() <= 32
        && kind.contains('.')
        && kind.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
        })
}

fn check_id(id: &str) -> Result<(), ApprovalError> {
    if !valid_id(id) {
        return Err(ApprovalError::InvalidInput("expected an approval ID"));
    }
    Ok(())
}

fn check_response(
    mut response: Value,
    requester: &str,
    id: Option<&str>,
    binding: Option<Binding<'_>>,
    state: Option<ApprovalState>,
) -> Result<Approval, ApprovalError> {
    match response["type"].as_str() {
        Some("approval") => {}
        Some("error") => {
            if let Some(code) = response["code"].as_str().filter(|code| {
                !code.is_empty()
                    && code
                        .bytes()
                        .all(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_'))
            }) {
                return Err(ApprovalError::Daemon { code: code.into() });
            }
            return Err(ApprovalError::UnexpectedResponse);
        }
        _ => return Err(ApprovalError::UnexpectedResponse),
    }
    let approval: Approval = serde_json::from_value(response["approval"].take())
        .map_err(|_| ApprovalError::UnexpectedResponse)?;
    if !valid_id(&approval.id)
        || approval.requester != requester
        || approval.handler.is_some()
        || approval.payload.is_some()
        || !valid_kind(&approval.kind)
        || !approval
            .subject_sha256
            .as_deref()
            .is_some_and(is_sha256_hex)
        || id.is_some_and(|id| approval.id != id)
        || binding.is_some_and(|binding| !binding.matches(&approval))
        || state.is_some_and(|state| approval.state != state)
    {
        return Err(ApprovalError::UnexpectedResponse);
    }
    Ok(approval)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "apr_00000000000000000000000000000001";
    const DIGEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn response() -> Value {
        json!({
            "type": "approval",
            "approval": {
                "id": ID,
                "requester": "adapter:repo",
                "requester_via": "adapter",
                "kind": "repo.publish",
                "subject": "release notes",
                "subject_sha256": DIGEST,
                "purpose": "Publish the current release notes.",
                "state": "consumed",
                "created_at": "2030-01-01T01:00:00Z",
                "expires_at": "2030-01-01T01:05:00Z"
            }
        })
    }

    #[test]
    fn approval_client_rejects_a_mismatched_answer() {
        let kind = kind("Repo", "Publish");
        let binding = Binding::new(&kind, "release notes", DIGEST).unwrap();
        let check = |response| {
            check_response(
                response,
                "adapter:repo",
                Some(ID),
                Some(binding),
                Some(ApprovalState::Consumed),
            )
        };
        assert_eq!(check(response()).unwrap().id, ID);
        for (field, value) in [
            ("id", json!("apr_00000000000000000000000000000002")),
            ("requester", json!("adapter:other")),
            ("kind", json!("repo.delete")),
            ("subject", json!("other notes")),
            ("subject_sha256", json!("a".repeat(64))),
            ("state", json!("approved")),
            ("handler", json!("repo")),
        ] {
            let mut reply = response();
            reply["approval"][field] = value;
            assert!(
                matches!(check(reply), Err(ApprovalError::UnexpectedResponse)),
                "{field}"
            );
        }
    }

    #[test]
    fn approval_client_preserves_the_daemon_error_code() {
        let result = check_response(
            json!({"type": "error", "code": "E_APPROVAL_NOT_FOUND"}),
            "adapter:repo",
            Some(ID),
            None,
            None,
        );
        assert_eq!(result.unwrap_err().code(), Some("E_APPROVAL_NOT_FOUND"));
    }
}
