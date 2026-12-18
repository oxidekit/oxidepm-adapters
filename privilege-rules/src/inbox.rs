use std::time::Duration;

use oxidepm_adapter_kit::scrub::clean_line;
use oxidepm_adapter_kit::state::StateDir;
use oxidepm_adapter_sdk::Host;
use oxidepm_core::actor::is_valid_label;
use oxidepm_core::approval::{payload_digest, valid_id, Approval, ApprovalState};
use oxidepm_time::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::rule::{self, Config, Entry, Rule, Rules};
use crate::{proposal, request, shape, Fault, INVALID_NOTE, MAX_RULES};

pub(crate) const AGENT_KIND: &str = "privilege.proposal";
pub(crate) const HANDLER: &str = "privilege-rules";
pub(crate) const MAX_PAYLOAD_CHARS: usize = 1024;
const MAX_TTL_HOURS: u32 = 30 * 24;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const INVALID_APPROVAL: Fault = ("invalid_approval", "A valid approval ID is required.");
const APPROVAL_NOT_FOUND: Fault = (
    "approval_not_found",
    "No agent privilege proposal was found for that approval ID.",
);
const APPROVAL_REQUIRED: Fault = (
    "approval_required",
    "An approved, unexpired and unused agent privilege proposal is required.",
);
const APPROVAL_UNAVAILABLE: Fault = (
    "approval_unavailable",
    "The daemon did not confirm this adapter's approval operation.",
);
const INVALID_PROPOSAL: Fault = (
    "invalid_proposal",
    "The agent proposal payload is missing, oversized, malformed, or does not match its approval binding.",
);
const INVALID_TTL: Fault = (
    "invalid_expiry",
    "Use a proposal lifetime from 1 to 720 hours.",
);

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentProposal {
    pub program: String,
    pub args: Vec<String>,
    pub runas: String,
    pub reason: String,
    pub ttl_hours: u32,
}

#[derive(Deserialize)]
struct ApprovalPage {
    approvals: Vec<Approval>,
    next_offset: Option<u32>,
}

pub(crate) fn is_agent_proposal(approval: &Approval) -> bool {
    approval.kind == AGENT_KIND
        && approval.handler.as_deref() == Some(HANDLER)
        && approval.requester_via == "agent"
        && approval
            .requester
            .strip_prefix("ai:")
            .is_some_and(is_valid_label)
}

impl AgentProposal {
    pub(crate) fn from_approval(approval: &Approval) -> Result<Self, Fault> {
        let (proposal, _) = Self::parse_bound(approval)?;
        if !(1..=MAX_TTL_HOURS).contains(&proposal.ttl_hours) {
            return Err(INVALID_TTL);
        }
        if !rule::valid_note(&proposal.reason, 200) {
            return Err(INVALID_NOTE);
        }
        Ok(proposal)
    }

    fn parse_bound(approval: &Approval) -> Result<(Self, String), Fault> {
        if !is_agent_proposal(approval) {
            return Err(INVALID_PROPOSAL);
        }
        let payload = approval.payload.as_deref().ok_or(INVALID_PROPOSAL)?;
        if payload.chars().nth(MAX_PAYLOAD_CHARS).is_some() {
            return Err(INVALID_PROPOSAL);
        }
        let digest = payload_digest(payload);
        if approval.subject_sha256.as_deref() != Some(digest.as_str()) {
            return Err(INVALID_PROPOSAL);
        }
        let proposal: Self = serde_json::from_str(payload).map_err(|_| INVALID_PROPOSAL)?;
        if approval.subject != format!("{} as {}", proposal.program, proposal.runas)
            || approval.purpose != proposal.reason
        {
            return Err(INVALID_PROPOSAL);
        }
        Ok((proposal, digest))
    }
}

pub(crate) async fn list(host: &Host, offset: u32) -> Result<Value, Fault> {
    let response = send_request(
        host,
        json!({
            "type": "approval.list",
            "handled_by_me": true,
            "offset": offset,
        }),
    )
    .await?;
    if response["type"].as_str() != Some("approvals") {
        return Err(APPROVAL_UNAVAILABLE);
    }
    let page: ApprovalPage = serde_json::from_value(response).map_err(|_| APPROVAL_UNAVAILABLE)?;
    let proposals = page
        .approvals
        .into_iter()
        .filter(|approval| valid_id(&approval.id) && is_agent_proposal(approval))
        .map(|approval| summarize_proposal(&approval))
        .collect::<Vec<_>>();
    Ok(json!({
        "proposals": proposals,
        "next_offset": page.next_offset,
    }))
}

fn summarize_proposal(approval: &Approval) -> Value {
    let parsed = AgentProposal::parse_bound(approval).ok().map(|(p, _)| p);
    json!({
        "id": clean_line(&approval.id, 64),
        "state": approval.state,
        "subject": clean_line(&approval.subject, 256),
        "purpose": clean_line(&approval.purpose, 200),
        "args": parsed.as_ref().map(|p| {
            p.args
                .iter()
                .take(16)
                .map(|arg| clean_line(arg, 200))
                .collect::<Vec<_>>()
        }),
        "ttl_hours": parsed.as_ref().map(|p| p.ttl_hours),
        "requester": clean_line(&approval.requester, 64),
        "expires_at": approval.expires_at,
    })
}

pub(crate) async fn show(
    host: &Host,
    state: &StateDir,
    id: &str,
    now: Timestamp,
) -> Result<Value, Fault> {
    if !valid_id(id) {
        return Err(INVALID_APPROVAL);
    }
    let approval = fetch_approval(host, id).await?;
    if !is_agent_proposal(&approval) {
        return Err(APPROVAL_NOT_FOUND);
    }
    let (proposal, _) = AgentProposal::parse_bound(&approval)?;
    let refusal = evaluate_proposal(state, &approval.id, &proposal, "preview", now)
        .err()
        .map(|(_, message)| clean_line(message, 256));
    Ok(json!({
        "id": clean_line(&approval.id, 64),
        "state": approval.state,
        "requester": clean_line(&approval.requester, 64),
        "expires_at": approval.expires_at,
        "program": clean_line(&proposal.program, 1024),
        "args": proposal
            .args
            .iter()
            .take(16)
            .map(|arg| clean_line(arg, 200))
            .collect::<Vec<_>>(),
        "runas": clean_line(&proposal.runas, 32),
        "reason": clean_line(&proposal.reason, 200),
        "ttl_hours": proposal.ttl_hours,
        "allowed": refusal.is_none(),
        "refusal": refusal,
    }))
}

pub(crate) async fn accept(
    host: &Host,
    state: &StateDir,
    id: &str,
    tag: &str,
    now: Timestamp,
) -> Result<Value, Fault> {
    if !valid_id(id) {
        return Err(INVALID_APPROVAL);
    }
    if !rule::valid_note(tag, 64) {
        return Err(INVALID_NOTE);
    }
    let approval = fetch_approval(host, id).await?;
    if !is_agent_proposal(&approval)
        || approval.state != ApprovalState::Approved
        || approval.expires_at <= now
    {
        return Err(APPROVAL_REQUIRED);
    }
    let (_, digest) = AgentProposal::parse_bound(&approval)?;
    let proposal = AgentProposal::from_approval(&approval)?;
    let (mut rules, rule) = evaluate_proposal(state, &approval.id, &proposal, tag, now)?;

    let consume_response = send_request(
        host,
        json!({
            "type": "approval.consume",
            "id": approval.id,
            "kind": AGENT_KIND,
            "subject": approval.subject,
            "subject_sha256": digest,
        }),
    )
    .await?;
    let consumed = decode_consume(consume_response, &approval)?;

    let mut metadata = rule.metadata(now);
    metadata["approval_id"] = json!(clean_line(&consumed.id, 64));
    metadata["requester"] = json!(clean_line(&consumed.requester, 64));
    metadata["decider"] = json!(consumed
        .decider
        .as_deref()
        .map(|decider| clean_line(decider, 64)));
    rules.0.insert(rule.command.id.clone(), rule);
    rules.save(state)?;
    request::note(host, "accept", rules.0.len(), Some(&digest)).await;
    Ok(metadata)
}

fn evaluate_proposal(
    state: &StateDir,
    approval_id: &str,
    proposal: &AgentProposal,
    tag: &str,
    now: Timestamp,
) -> Result<(Rules, Rule), Fault> {
    if !(1..=MAX_TTL_HOURS).contains(&proposal.ttl_hours) {
        return Err(INVALID_TTL);
    }
    if !rule::valid_note(tag, 64) || !rule::valid_note(&proposal.reason, 200) {
        return Err(INVALID_NOTE);
    }
    let config = Config::load(state)?;
    let rules = Rules::load(state)?;
    let rule_id = rule::approval_rule_id(approval_id).ok_or(INVALID_APPROVAL)?;
    let command = Entry {
        id: rule_id.clone(),
        program: proposal.program.clone(),
        args: proposal.args.clone(),
        run_as: proposal.runas.clone(),
    };
    command.validate()?;
    let rule = Rule {
        grantee: config.grantee.clone(),
        command,
        tag: tag.into(),
        reason: proposal.reason.clone(),
        expires: now + SignedDuration::from_hours(i64::from(proposal.ttl_hours)),
        proposal: None,
        approval_id: Some(approval_id.into()),
    };
    shape::render(&config.grantee, &[&rule])?;
    if rules.0.len() >= MAX_RULES
        || rules.0.contains_key(&rule_id)
        || config.find(&rule_id).is_some()
        || rules
            .0
            .values()
            .any(|existing| existing.command.same_action(&rule.command))
        || rules
            .0
            .values()
            .any(|existing| existing.approval_id.as_deref() == Some(approval_id))
    {
        return Err(proposal::EXISTS);
    }
    Ok((rules, rule))
}

async fn send_request(host: &Host, request: Value) -> Result<Value, Fault> {
    tokio::time::timeout(REQUEST_TIMEOUT, host.request(request))
        .await
        .map_err(|_| APPROVAL_UNAVAILABLE)?
        .map_err(|_| APPROVAL_UNAVAILABLE)
}

async fn fetch_approval(host: &Host, id: &str) -> Result<Approval, Fault> {
    let mut response = send_request(host, json!({ "type": "approval.show", "id": id })).await?;
    match response["type"].as_str() {
        Some("approval") => {}
        Some("error") if response["code"].as_str() == Some("E_APPROVAL_NOT_FOUND") => {
            return Err(APPROVAL_NOT_FOUND);
        }
        _ => return Err(APPROVAL_UNAVAILABLE),
    }
    let approval: Approval =
        serde_json::from_value(response["approval"].take()).map_err(|_| APPROVAL_UNAVAILABLE)?;
    if approval.id != id {
        return Err(APPROVAL_UNAVAILABLE);
    }
    Ok(approval)
}

fn decode_consume(mut response: Value, expected: &Approval) -> Result<Approval, Fault> {
    match response["type"].as_str() {
        Some("approval") => {}
        Some("error")
            if matches!(
                response["code"].as_str(),
                Some("E_APPROVAL_NOT_FOUND" | "E_APPROVAL_EXPIRED" | "E_APPROVAL_CONFLICT")
            ) =>
        {
            return Err(APPROVAL_REQUIRED);
        }
        _ => return Err(APPROVAL_UNAVAILABLE),
    }
    let consumed: Approval =
        serde_json::from_value(response["approval"].take()).map_err(|_| APPROVAL_UNAVAILABLE)?;
    if consumed.state != ApprovalState::Consumed || !same_binding(expected, &consumed) {
        return Err(APPROVAL_UNAVAILABLE);
    }
    Ok(consumed)
}

fn same_binding(first: &Approval, second: &Approval) -> bool {
    first.id == second.id
        && first.kind == second.kind
        && first.handler == second.handler
        && first.requester == second.requester
        && first.requester_via == second.requester_via
        && first.subject == second.subject
        && first.subject_sha256 == second.subject_sha256
        && first.purpose == second.purpose
        && first.payload == second.payload
        && first.decider == second.decider
}

#[cfg(test)]
mod tests {
    use oxidepm_core::approval::{payload_digest, Approval, ApprovalState};
    use serde_json::json;

    use super::*;

    const SAMPLE_ID: &str = "apr_0123456789abcdef0123456789abcdef";

    fn sample_payload() -> String {
        json!({
            "program": "/opt/fixture/report",
            "args": ["status"],
            "runas": "root",
            "reason": "Check report status",
            "ttl_hours": 24,
        })
        .to_string()
    }

    fn sample_approval(payload: Option<String>) -> Approval {
        let now = Timestamp::now();
        let digest = payload.as_deref().map(payload_digest);
        Approval {
            id: SAMPLE_ID.into(),
            requester: "ai:demo".into(),
            requester_via: "agent".into(),
            kind: AGENT_KIND.into(),
            subject: "/opt/fixture/report as root".into(),
            subject_sha256: digest,
            purpose: "Check report status".into(),
            state: ApprovalState::Approved,
            created_at: now,
            expires_at: now + SignedDuration::from_mins(10),
            decider: Some("human:cli".into()),
            decided_at: Some(now),
            decision_note: None,
            consumed_at: None,
            handler: Some(HANDLER.into()),
            payload,
        }
    }

    #[test]
    fn from_approval_accepts_valid_bound_proposal() {
        let approval = sample_approval(Some(sample_payload()));
        let parsed = AgentProposal::from_approval(&approval).unwrap();
        assert_eq!(parsed.program, "/opt/fixture/report");
        assert_eq!(parsed.args, vec!["status"]);
        assert_eq!(parsed.runas, "root");
        assert_eq!(parsed.reason, "Check report status");
        assert_eq!(parsed.ttl_hours, 24);
    }

    #[test]
    fn from_approval_refuses_tampered_digest_and_bad_bindings() {
        let mut tampered_digest = sample_approval(Some(sample_payload()));
        tampered_digest.subject_sha256 = Some("0".repeat(64));
        assert_eq!(
            AgentProposal::from_approval(&tampered_digest).unwrap_err(),
            INVALID_PROPOSAL
        );

        let mut missing_digest = sample_approval(Some(sample_payload()));
        missing_digest.subject_sha256 = None;
        assert_eq!(
            AgentProposal::from_approval(&missing_digest).unwrap_err(),
            INVALID_PROPOSAL
        );

        let missing_payload = sample_approval(None);
        assert_eq!(
            AgentProposal::from_approval(&missing_payload).unwrap_err(),
            INVALID_PROPOSAL
        );

        let mut wrong_subject = sample_approval(Some(sample_payload()));
        wrong_subject.subject = "/opt/fixture/other as root".into();
        assert_eq!(
            AgentProposal::from_approval(&wrong_subject).unwrap_err(),
            INVALID_PROPOSAL
        );

        let mut wrong_purpose = sample_approval(Some(sample_payload()));
        wrong_purpose.purpose = "Different approval purpose".into();
        assert_eq!(
            AgentProposal::from_approval(&wrong_purpose).unwrap_err(),
            INVALID_PROPOSAL
        );

        let mut unknown_field = json!({
            "program": "/opt/fixture/report",
            "args": ["status"],
            "runas": "root",
            "reason": "Check report status",
            "ttl_hours": 24,
            "extra": 1,
        });
        let unknown_approval = sample_approval(Some(unknown_field.to_string()));
        assert_eq!(
            AgentProposal::from_approval(&unknown_approval).unwrap_err(),
            INVALID_PROPOSAL
        );

        unknown_field.as_object_mut().unwrap().remove("extra");
        let mut padded = unknown_field.to_string();
        padded.push_str(&" ".repeat(MAX_PAYLOAD_CHARS - padded.chars().count()));
        assert!(AgentProposal::from_approval(&sample_approval(Some(padded.clone()))).is_ok());
        padded.push(' ');
        assert_eq!(
            AgentProposal::from_approval(&sample_approval(Some(padded))).unwrap_err(),
            INVALID_PROPOSAL
        );
    }

    #[test]
    fn from_approval_refuses_wrong_metadata_or_bounds() {
        let mut wrong_handler = sample_approval(Some(sample_payload()));
        wrong_handler.handler = Some("other".into());
        assert!(!is_agent_proposal(&wrong_handler));
        assert_eq!(
            AgentProposal::from_approval(&wrong_handler).unwrap_err(),
            INVALID_PROPOSAL
        );

        let mut wrong_kind = sample_approval(Some(sample_payload()));
        wrong_kind.kind = "privilege.rules".into();
        assert!(!is_agent_proposal(&wrong_kind));

        let mut main_socket = sample_approval(Some(sample_payload()));
        main_socket.requester_via = "main".into();
        assert!(!is_agent_proposal(&main_socket));

        let mut human_requester = sample_approval(Some(sample_payload()));
        human_requester.requester = "human:cli".into();
        assert!(!is_agent_proposal(&human_requester));

        let mut invalid_ai_label = sample_approval(Some(sample_payload()));
        invalid_ai_label.requester = "ai:bad label!".into();
        assert!(!is_agent_proposal(&invalid_ai_label));

        for ttl in [0, 721] {
            let payload = json!({
                "program": "/opt/fixture/report",
                "args": ["status"],
                "runas": "root",
                "reason": "Check report status",
                "ttl_hours": ttl,
            })
            .to_string();
            assert_eq!(
                AgentProposal::from_approval(&sample_approval(Some(payload))).unwrap_err(),
                INVALID_TTL
            );
        }

        let bad_reason = json!({
            "program": "/opt/fixture/report",
            "args": ["status"],
            "runas": "root",
            "reason": "   ",
            "ttl_hours": 24,
        })
        .to_string();
        let mut bad_reason_approval = sample_approval(Some(bad_reason));
        bad_reason_approval.purpose = "   ".into();
        assert_eq!(
            AgentProposal::from_approval(&bad_reason_approval).unwrap_err(),
            INVALID_NOTE
        );
    }

    #[test]
    fn inbox_summary_includes_args_and_ttl_hours() {
        let valid = sample_approval(Some(sample_payload()));
        let summary = summarize_proposal(&valid);
        assert_eq!(summary["args"], json!(["status"]));
        assert_eq!(summary["ttl_hours"], json!(24));
        assert_eq!(summary["purpose"], json!("Check report status"));

        let mut mismatched = sample_approval(Some(sample_payload()));
        mismatched.purpose = "Unrelated purpose".into();
        let summary = summarize_proposal(&mismatched);
        assert!(summary["args"].is_null());
        assert!(summary["ttl_hours"].is_null());
    }
}
