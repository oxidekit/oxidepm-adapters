use std::time::Duration;

use oxidepm_adapter_relay::{valid_pane, valid_peer};
use oxidepm_adapter_sdk::Host;
use oxidepm_core::actor::is_valid_label;
use oxidepm_core::approval::{payload_digest, sanitize_text, valid_id, Approval, ApprovalState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) const AGENT_KIND: &str = "relay.agent_paste";
pub(crate) const HANDLER: &str = "relay";
pub(crate) const MAX_PAYLOAD_CHARS: usize = 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentPaste {
    pub target: String,
    pub peer: String,
    pub text: String,
}

#[derive(Deserialize)]
struct ApprovalPage {
    approvals: Vec<Approval>,
    next_offset: Option<u32>,
}

pub(crate) fn is_agent_paste(approval: &Approval) -> bool {
    approval.kind == AGENT_KIND
        && approval.handler.as_deref() == Some(HANDLER)
        && approval.requester_via == "agent"
        && approval
            .requester
            .strip_prefix("ai:")
            .is_some_and(is_valid_label)
}

impl AgentPaste {
    pub(crate) fn from_approval(approval: &Approval) -> Result<(Self, String), String> {
        if !is_agent_paste(approval) {
            return Err("no relay agent paste request with that approval ID".into());
        }
        let payload = approval
            .payload
            .as_deref()
            .ok_or("relay approval has no payload")?;
        if payload.chars().nth(MAX_PAYLOAD_CHARS).is_some() {
            return Err("relay payload exceeds 1024 characters".into());
        }
        let digest = payload_digest(payload);
        if approval.subject_sha256.as_deref() != Some(digest.as_str()) {
            return Err("relay payload does not match its SHA-256 digest".into());
        }
        let request: Self = serde_json::from_str(payload).map_err(|error| {
            format!(
                "invalid relay payload: {}",
                sanitize_text(&error.to_string())
            )
        })?;
        if !valid_pane(&request.target) || !valid_peer(&request.peer) {
            return Err("invalid relay target or peer".into());
        }
        if approval.subject != format!("paste to pane {} from {}", request.target, request.peer) {
            return Err("relay payload target and peer do not match the approval subject".into());
        }
        Ok((request, digest))
    }
}

pub(crate) async fn list(host: &Host, offset: u32) -> Result<Value, String> {
    let response = send(
        host,
        json!({
            "type": "approval.list",
            "handled_by_me": true,
            "offset": offset,
        }),
        "approvals",
    )
    .await?;
    let page: ApprovalPage =
        serde_json::from_value(response).map_err(|_| "unexpected approval response".to_owned())?;
    let requests: Vec<Value> = page
        .approvals
        .into_iter()
        .filter(is_agent_paste)
        .map(|approval| {
            json!({
                "id": approval.id,
                "state": approval.state,
                "subject": approval.subject,
                "requester": approval.requester,
                "expires_at": approval.expires_at,
            })
        })
        .collect();
    Ok(json!({
        "requests": requests,
        "next_offset": page.next_offset,
    }))
}

pub(crate) async fn show_approval(host: &Host, id: &str) -> Result<Approval, String> {
    if !valid_id(id) {
        return Err("a valid approval ID is required".into());
    }
    let response = send(host, json!({"type": "approval.show", "id": id}), "approval").await?;
    let approval = decode_approval(response)?;
    if approval.id != id {
        return Err("unexpected approval ID".into());
    }
    if !is_agent_paste(&approval) {
        return Err("no relay agent paste request with that approval ID".into());
    }
    Ok(approval)
}

pub(crate) async fn consume_approval(
    host: &Host,
    approval: &Approval,
    payload_sha256: &str,
) -> Result<Approval, String> {
    let response = send(
        host,
        json!({
            "type": "approval.consume",
            "id": approval.id,
            "kind": AGENT_KIND,
            "subject": approval.subject,
            "subject_sha256": payload_sha256,
        }),
        "approval",
    )
    .await?;
    let consumed = decode_approval(response)?;
    if consumed.state != ApprovalState::Consumed || !same_binding(approval, &consumed) {
        return Err("unexpected relay approval consume response".into());
    }
    Ok(consumed)
}

async fn send(host: &Host, request: Value, expected_type: &str) -> Result<Value, String> {
    let response = tokio::time::timeout(REQUEST_TIMEOUT, host.request(request))
        .await
        .map_err(|_| "approval request timed out".to_owned())?
        .map_err(|_| "approval host request failed".to_owned())?;
    expect(response, expected_type)
}

fn expect(response: Value, expected_type: &str) -> Result<Value, String> {
    match response["type"].as_str() {
        Some(actual) if actual == expected_type => Ok(response),
        Some("error") => {
            let code = response["code"]
                .as_str()
                .filter(|code| {
                    !code.is_empty()
                        && code
                            .bytes()
                            .all(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_'))
                })
                .unwrap_or("approval denied");
            let message = response["message"]
                .as_str()
                .map(sanitize_text)
                .filter(|msg| !msg.is_empty())
                .unwrap_or_else(|| "approval request failed".into());
            Err(format!("{code}: {message}"))
        }
        _ => Err("unexpected approval response".into()),
    }
}

fn decode_approval(mut response: Value) -> Result<Approval, String> {
    serde_json::from_value(response["approval"].take())
        .map_err(|_| "unexpected approval response".to_owned())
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

#[cfg(test)]
mod tests {
    use oxidepm_adapter_kit::actor::require_human;
    use oxidepm_adapter_proto::messages::ActorView;
    use oxidepm_time::{SignedDuration, Timestamp};

    use super::*;

    fn sample_approval(payload: &str) -> Approval {
        let now = Timestamp::now();
        Approval {
            id: "apr_0123456789abcdef0123456789abcdef".into(),
            requester: "ai:demo".into(),
            requester_via: "agent".into(),
            kind: AGENT_KIND.into(),
            subject: "paste to pane %1 from fixture".into(),
            subject_sha256: Some(payload_digest(payload)),
            purpose: "Share status update".into(),
            state: ApprovalState::Approved,
            created_at: now.into(),
            expires_at: (now + SignedDuration::from_mins(5)).into(),
            decider: Some("human:cli".into()),
            decided_at: Some(now.into()),
            decision_note: None,
            consumed_at: None,
            handler: Some(HANDLER.into()),
            payload: Some(payload.into()),
        }
    }

    #[test]
    fn valid_agent_paste_parses_and_binds_digest() {
        let payload = r#"{"target":"%1","peer":"fixture","text":"hello"}"#;
        let approval = sample_approval(payload);
        let (parsed, digest) = AgentPaste::from_approval(&approval).unwrap();
        assert_eq!(
            parsed,
            AgentPaste {
                target: "%1".into(),
                peer: "fixture".into(),
                text: "hello".into(),
            }
        );
        assert_eq!(digest, payload_digest(payload));
    }

    #[test]
    fn tampered_digest_or_missing_or_oversized_payload_is_refused() {
        let payload = r#"{"target":"%1","peer":"fixture","text":"hello"}"#;

        let mut tampered = sample_approval(payload);
        tampered.subject_sha256 = Some("a".repeat(64));
        assert!(AgentPaste::from_approval(&tampered)
            .unwrap_err()
            .contains("SHA-256 digest"));

        let mut missing = sample_approval(payload);
        missing.payload = None;
        assert!(AgentPaste::from_approval(&missing)
            .unwrap_err()
            .contains("no payload"));

        let mut oversized_raw = payload.to_owned();
        oversized_raw.push_str(&" ".repeat(MAX_PAYLOAD_CHARS + 1 - oversized_raw.chars().count()));
        let oversized = sample_approval(&oversized_raw);
        assert!(AgentPaste::from_approval(&oversized)
            .unwrap_err()
            .contains("exceeds 1024 characters"));
    }

    #[test]
    fn unknown_fields_invalid_targets_and_subject_mismatch_are_refused() {
        for bad_payload in [
            r#"{"target":"%1","peer":"fixture","text":"hi","enter":true}"#,
            r#"{"target":"%1","peer":"fixture","text":"hi","file":"ready"}"#,
            r#"{"target":"%1","peer":"fixture","text":"hi","endpoint":"/tmp/sock"}"#,
            r#"{"target":"%01","peer":"fixture","text":"hi"}"#,
            r#"{"target":"%1","peer":"bad peer","text":"hi"}"#,
        ] {
            let approval = sample_approval(bad_payload);
            assert!(
                AgentPaste::from_approval(&approval).is_err(),
                "{bad_payload}"
            );
        }

        let payload = r#"{"target":"%1","peer":"fixture","text":"hi"}"#;
        let mut wrong_subject = sample_approval(payload);
        wrong_subject.subject = "paste to pane %2 from fixture".into();
        assert!(AgentPaste::from_approval(&wrong_subject)
            .unwrap_err()
            .contains("subject"));
    }

    #[test]
    fn non_agent_or_other_handler_or_wrong_kind_is_rejected() {
        let payload = r#"{"target":"%1","peer":"fixture","text":"hi"}"#;

        let mut main_via = sample_approval(payload);
        main_via.requester_via = "main".into();
        assert!(!is_agent_paste(&main_via));
        assert!(AgentPaste::from_approval(&main_via).is_err());

        let mut human_req = sample_approval(payload);
        human_req.requester = "human:cli".into();
        assert!(!is_agent_paste(&human_req));

        let mut invalid_ai_label = sample_approval(payload);
        invalid_ai_label.requester = "ai:bad label".into();
        assert!(!is_agent_paste(&invalid_ai_label));

        let mut other_handler = sample_approval(payload);
        other_handler.handler = Some("other".into());
        assert!(!is_agent_paste(&other_handler));

        let mut wrong_kind = sample_approval(payload);
        wrong_kind.kind = "relay.paste".into();
        assert!(!is_agent_paste(&wrong_kind));
    }

    #[test]
    fn require_human_rejects_ai_actor() {
        let ai = ActorView {
            class: "ai".into(),
            label: "demo".into(),
        };
        assert!(require_human(&ai).is_err());
    }
}
