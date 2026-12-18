//! Human inspection and fulfillment of agent-filed approval requests.

use std::time::Duration;

use oxidepm_adapter_kit::scrub::clean_line;
use oxidepm_adapter_sdk::{HostError, Output};
use oxidepm_core::actor::is_valid_label;
use oxidepm_core::approval::{payload_digest, valid_id, Approval, ApprovalState};
use oxidepm_time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::decide::{decide, Recipient};
use crate::exec::{self, Approved};
use crate::policy::valid_name;
use crate::uses::Uses;
use crate::{Error, Flow, Policy, Secret};

pub(crate) const AGENT_KIND: &str = "secrets.agent_request";
pub(crate) const HANDLER: &str = "secrets";
pub(crate) const MAX_PAYLOAD_CHARS: usize = 1024;
const PURPOSE_CHARS: usize = 200;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AgentRequest {
    pub name: String,
    pub purpose: String,
    #[serde(flatten)]
    pub target: AgentTarget,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum AgentTarget {
    Run,
    App { app: String },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum RawAgentRequest {
    Run {
        name: String,
        purpose: String,
    },
    App {
        name: String,
        purpose: String,
        app: String,
    },
}

impl From<RawAgentRequest> for AgentRequest {
    fn from(raw: RawAgentRequest) -> Self {
        match raw {
            RawAgentRequest::Run { name, purpose } => Self {
                name,
                purpose,
                target: AgentTarget::Run,
            },
            RawAgentRequest::App { name, purpose, app } => Self {
                name,
                purpose,
                target: AgentTarget::App { app },
            },
        }
    }
}

impl AgentRequest {
    pub(crate) fn recipient(&self) -> Recipient {
        match &self.target {
            AgentTarget::Run => Recipient::Run,
            AgentTarget::App { app } => Recipient::App {
                name: app.clone(),
                id: None,
            },
        }
    }

    pub(crate) fn from_approval(approval: &Approval) -> Result<(Self, String), Error> {
        if !is_agent_request(approval) {
            return Err(Error::InvalidAgentRequest);
        }
        let payload = approval
            .payload
            .as_deref()
            .ok_or(Error::InvalidAgentRequest)?;
        if payload.chars().nth(MAX_PAYLOAD_CHARS).is_some() {
            return Err(Error::InvalidAgentRequest);
        }
        let digest = payload_digest(payload);
        if approval.subject_sha256.as_deref() != Some(digest.as_str()) {
            return Err(Error::InvalidAgentRequest);
        }
        let raw: RawAgentRequest =
            serde_json::from_str(payload).map_err(|_| Error::InvalidAgentRequest)?;
        let request = Self::from(raw);
        let recipient = request.recipient();
        if !valid_name(&request.name)
            || !recipient.valid()
            || request.purpose.trim().is_empty()
            || clean_line(&request.purpose, PURPOSE_CHARS) != request.purpose
        {
            return Err(Error::InvalidAgentRequest);
        }
        if approval.subject != format!("{} for {}", request.name, recipient.label()) {
            return Err(Error::InvalidAgentRequest);
        }
        if approval.purpose != request.purpose {
            return Err(Error::InvalidAgentRequest);
        }
        Ok((request, digest))
    }
}

pub(crate) fn is_agent_request(approval: &Approval) -> bool {
    approval.kind == AGENT_KIND
        && approval.handler.as_deref() == Some(HANDLER)
        && approval.requester_via == "agent"
        && approval
            .requester
            .strip_prefix("ai:")
            .is_some_and(is_valid_label)
}

fn same_agent_binding(first: &Approval, second: &Approval) -> bool {
    first.id == second.id
        && first.kind == second.kind
        && first.handler == second.handler
        && first.requester == second.requester
        && first.requester_via == second.requester_via
        && first.subject == second.subject
        && first.subject_sha256 == second.subject_sha256
        && first.payload == second.payload
        && first.purpose == second.purpose
        && first.decider == second.decider
}

fn map_daemon_error(response: &Value) -> Error {
    match response["code"].as_str() {
        Some("E_APPROVAL_NOT_FOUND") => Error::UnknownGrant,
        Some("E_APPROVAL_EXPIRED") => Error::NotApproved(ApprovalState::Expired),
        Some("E_RATE_LIMITED") => Error::ApprovalRate,
        _ => Error::ApprovalUnavailable,
    }
}

#[derive(Deserialize)]
struct ApprovalPage {
    approvals: Vec<Approval>,
    next_offset: Option<u32>,
}

type ClaimedDelivery = (Value, Option<(String, Approved, Secret)>);

impl Flow<'_> {
    pub async fn inbox(&self, offset: u32) -> Result<Value, Error> {
        let response = self
            .host_request(json!({
                "type": "approval.list",
                "handled_by_me": true,
                "offset": offset,
            }))
            .await?;
        if response["type"] == "error" {
            return Err(map_daemon_error(&response));
        }
        if response["type"] != "approvals" {
            return Err(Error::ApprovalUnavailable);
        }
        let page: ApprovalPage =
            serde_json::from_value(response).map_err(|_| Error::ApprovalUnavailable)?;
        let requests: Vec<Value> = page
            .approvals
            .into_iter()
            .filter(is_agent_request)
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

    pub async fn inbox_show(&self, id: &str) -> Result<Value, Error> {
        let approval = self.show_agent_approval(id).await?;
        let (request, _) = AgentRequest::from_approval(&approval)?;
        let policy = Policy::load(self.state)?;
        let mut recipient = request.recipient();
        let refusal = match recipient.app_info(self.host).await {
            Ok(app) => {
                recipient.bind_app(app.as_ref());
                match decide(
                    &policy,
                    &request.name,
                    Some(&request.purpose),
                    &recipient,
                    app.as_ref(),
                ) {
                    Ok(_) => match recipient {
                        Recipient::Run => {
                            let program = policy
                                .entry(&request.name)
                                .and_then(|entry| entry.exec.as_deref())
                                .and_then(<[String]>::first);
                            match program {
                                Some(program) if exec::runnable(self.state, program) => None,
                                _ => Some(Error::ExecRefused.to_string()),
                            }
                        }
                        Recipient::App { .. } => None,
                        Recipient::Rotate { .. } => Some(Error::Binding.to_string()),
                    },
                    Err(error) => Some(error.to_string()),
                }
            }
            Err(error @ Error::Denied(_)) => Some(error.to_string()),
            Err(error) => return Err(error),
        };
        let policy_allowed = refusal.is_none();
        let active = policy_allowed && approval.expires_at > Timestamp::now().into();
        let next = match approval.state {
            ApprovalState::Pending if active => vec![
                format!("oxidepm approvals approve {}", approval.id),
                format!("oxidepm secrets accept {}", approval.id),
            ],
            ApprovalState::Approved if active => {
                vec![format!("oxidepm secrets accept {}", approval.id)]
            }
            _ => Vec::new(),
        };
        Ok(json!({
            "id": approval.id,
            "state": approval.state,
            "requester": approval.requester,
            "expires_at": approval.expires_at,
            "name": request.name,
            "mode": recipient.mode(),
            "target": recipient.label(),
            "purpose": request.purpose,
            "policy_allowed": policy_allowed,
            "refusal": refusal,
            "next": next,
        }))
    }

    pub async fn accept_agent_request(
        &self,
        uses: &mut Uses,
        id: &str,
        out: &Output,
    ) -> Result<Value, Error> {
        let (mut result, delivery) = match self.claim_agent_request(uses, id).await {
            Ok(claimed) => claimed,
            Err(error) => {
                if error != Error::UsesFile {
                    self.record(
                        uses,
                        format!("agent accept refused (approval {})", crate::audit_id(id)),
                    )
                    .await?;
                }
                return Err(error);
            }
        };
        if let Some((name, command, secret)) = delivery {
            self.deliver(uses, &name, id, command, secret, out, &mut result)
                .await?;
        }
        Ok(result)
    }

    async fn claim_agent_request(
        &self,
        uses: &mut Uses,
        id: &str,
    ) -> Result<ClaimedDelivery, Error> {
        let approval = self.show_agent_approval(id).await?;
        if approval.state != ApprovalState::Approved {
            return Err(Error::NotApproved(approval.state));
        }
        if approval.expires_at <= Timestamp::now().into() {
            return Err(Error::NotApproved(ApprovalState::Expired));
        }
        let (request, digest) = AgentRequest::from_approval(&approval)?;
        let policy = Policy::load(self.state)?;
        let mut recipient = request.recipient();
        let app = recipient.app_info(self.host).await?;
        recipient.bind_app(app.as_ref());
        decide(
            &policy,
            &request.name,
            Some(&request.purpose),
            &recipient,
            app.as_ref(),
        )?;
        let delivery = match recipient {
            Recipient::Run => Some(self.prepare_run_for_policy(&policy, &request.name)?),
            Recipient::App { .. } => None,
            Recipient::Rotate { .. } => return Err(Error::InvalidAgentRequest),
        };
        let consumed = match self.consume_agent_approval(&approval, &digest).await {
            Ok(consumed) => consumed,
            Err(error) => {
                if delivery.is_some() {
                    exec::clear_run_dir(self.state);
                }
                return Err(error);
            }
        };
        let note = format!(
            "accepted agent request {} for {} by {} (approval {})",
            request.name,
            recipient.label(),
            approval.requester,
            approval.id,
        );
        if let Err(error) = self.record(uses, note).await {
            if delivery.is_some() {
                exec::clear_run_dir(self.state);
            }
            return Err(error);
        }
        let result = json!({
            "id": approval.id,
            "name": request.name,
            "target": recipient.label(),
            "requester": approval.requester,
            "decider": consumed.decider,
            "state": "consumed",
        });
        let delivery = delivery.map(|(command, secret)| (request.name, command, secret));
        Ok((result, delivery))
    }

    async fn show_agent_approval(&self, id: &str) -> Result<Approval, Error> {
        if !valid_id(id) {
            return Err(Error::UnknownGrant);
        }
        let mut response = self
            .host_request(json!({ "type": "approval.show", "id": id }))
            .await?;
        if response["type"] == "error" {
            return Err(map_daemon_error(&response));
        }
        if response["type"] != "approval" {
            return Err(Error::ApprovalUnavailable);
        }
        let approval: Approval = serde_json::from_value(response["approval"].take())
            .map_err(|_| Error::ApprovalUnavailable)?;
        if approval.id != id {
            return Err(Error::ApprovalUnavailable);
        }
        if !is_agent_request(&approval) {
            return Err(Error::UnknownGrant);
        }
        Ok(approval)
    }

    async fn consume_agent_approval(
        &self,
        approval: &Approval,
        digest: &str,
    ) -> Result<Approval, Error> {
        let mut response = self
            .host_request(json!({
                "type": "approval.consume",
                "id": approval.id,
                "kind": AGENT_KIND,
                "subject": approval.subject,
                "subject_sha256": digest,
            }))
            .await?;
        if response["type"] == "error" {
            return Err(map_daemon_error(&response));
        }
        if response["type"] != "approval" {
            return Err(Error::ApprovalUnavailable);
        }
        let consumed: Approval = serde_json::from_value(response["approval"].take())
            .map_err(|_| Error::ApprovalUnavailable)?;
        if consumed.state != ApprovalState::Consumed || !same_agent_binding(approval, &consumed) {
            return Err(Error::Binding);
        }
        Ok(consumed)
    }

    async fn host_request(&self, request: Value) -> Result<Value, Error> {
        tokio::time::timeout(REQUEST_TIMEOUT, self.host.request(request))
            .await
            .map_err(|_| Error::ApprovalUnavailable)?
            .map_err(|error| match error {
                HostError::Refused(ref obj) if obj.name() == Some("E_RATE_LIMITED") => {
                    Error::ApprovalRate
                }
                _ => Error::ApprovalUnavailable,
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use oxidepm_adapter_proto::limits::Limits;
    use oxidepm_adapter_proto::manifest::Kind;
    use oxidepm_adapter_proto::messages::{
        method, ActorView, EventParams, Grant, InitPaths, InitializeParams, InvokeParams,
        InvokeResult, NameVersion,
    };
    use oxidepm_adapter_proto::permissions::{HostLevel, HostScope};
    use oxidepm_adapter_proto::{AsyncFrameReader, Frame, Read};
    use oxidepm_adapter_sdk::{run_session_on, Host, Output, Service};
    use oxidepm_time::SignedDuration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    use super::*;
    use crate::SecretsService;

    const ID: &str = "apr_0123456789abcdef0123456789abcdef";

    fn sample_approval(subject: &str, purpose: &str, payload: &str) -> Approval {
        let now = Timestamp::now();
        Approval {
            id: ID.into(),
            requester: "ai:demo".into(),
            requester_via: "agent".into(),
            kind: AGENT_KIND.into(),
            subject: subject.into(),
            subject_sha256: Some(payload_digest(payload)),
            purpose: purpose.into(),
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
    fn valid_run_and_app_requests_parse_and_bind() {
        let run_json = r#"{"name":"Build.Token","purpose":"Read build metadata","mode":"run"}"#;
        let run_approval = sample_approval("Build.Token for run", "Read build metadata", run_json);
        let (parsed, digest) = AgentRequest::from_approval(&run_approval).unwrap();
        assert_eq!(
            parsed,
            AgentRequest {
                name: "Build.Token".into(),
                purpose: "Read build metadata".into(),
                target: AgentTarget::Run,
            }
        );
        assert_eq!(digest, payload_digest(run_json));

        let app_json =
            r#"{"name":"Build.Token","purpose":"Read build metadata","mode":"app","app":"job-1"}"#;
        let app_approval =
            sample_approval("Build.Token for job-1", "Read build metadata", app_json);
        let (parsed, _) = AgentRequest::from_approval(&app_approval).unwrap();
        assert_eq!(
            parsed,
            AgentRequest {
                name: "Build.Token".into(),
                purpose: "Read build metadata".into(),
                target: AgentTarget::App {
                    app: "job-1".into()
                },
            }
        );
    }

    #[test]
    fn tampered_digest_oversized_or_malformed_payloads_are_refused() {
        let valid_json = r#"{"name":"Build","purpose":"Read metadata","mode":"run"}"#;

        // Tampered digest.
        let mut bad_digest = sample_approval("Build for run", "Read metadata", valid_json);
        bad_digest.subject_sha256 = Some("0".repeat(64));
        assert_eq!(
            AgentRequest::from_approval(&bad_digest).unwrap_err(),
            Error::InvalidAgentRequest
        );

        // Missing digest.
        let mut missing_digest = sample_approval("Build for run", "Read metadata", valid_json);
        missing_digest.subject_sha256 = None;
        assert_eq!(
            AgentRequest::from_approval(&missing_digest).unwrap_err(),
            Error::InvalidAgentRequest
        );

        // Missing payload.
        let mut missing_payload = sample_approval("Build for run", "Read metadata", valid_json);
        missing_payload.payload = None;
        assert_eq!(
            AgentRequest::from_approval(&missing_payload).unwrap_err(),
            Error::InvalidAgentRequest
        );

        // Oversized payload (> 1024 chars).
        let mut padded = valid_json.to_owned();
        padded.push_str(&" ".repeat(MAX_PAYLOAD_CHARS - padded.chars().count()));
        assert!(AgentRequest::from_approval(&sample_approval(
            "Build for run",
            "Read metadata",
            &padded
        ))
        .is_ok());
        padded.push(' ');
        assert_eq!(
            AgentRequest::from_approval(&sample_approval(
                "Build for run",
                "Read metadata",
                &padded
            ))
            .unwrap_err(),
            Error::InvalidAgentRequest
        );

        // Unknown fields, forbidden modes, duplicate keys, control chars, mismatched subject/purpose.
        for bad_payload in [
            r#"{"name":"Build","purpose":"Read metadata","mode":"run","extra":1}"#,
            r#"{"name":"Build","purpose":"Read metadata","mode":"run","app":"job-1"}"#,
            r#"{"name":"Build","purpose":"Read metadata","mode":"run","exec":["/bin/true"]}"#,
            r#"{"name":"Build","purpose":"Read metadata","mode":"run","count":1}"#,
            r#"{"name":"Build","purpose":"Read metadata","mode":"run","key":"/tmp/x#K"}"#,
            r#"{"name":"Build","purpose":"Read metadata","mode":"rotate"}"#,
            r#"{"name":"Build","purpose":"Read metadata","mode":"app"}"#,
            r#"{"name":"Build","purpose":"Read metadata","mode":"app","app":"job-1","extra":1}"#,
            r#"{"name":"Build","name":"Other","purpose":"Read metadata","mode":"run"}"#,
            r#"{"name":"Build","purpose":"   ","mode":"run"}"#,
            r#"{"name":"Build","purpose":"line1\nline2","mode":"run"}"#,
            r#"{"name":"bad/name","purpose":"Read metadata","mode":"run"}"#,
        ] {
            let approval = sample_approval("Build for run", "Read metadata", bad_payload);
            assert_eq!(
                AgentRequest::from_approval(&approval).unwrap_err(),
                Error::InvalidAgentRequest,
                "{bad_payload}"
            );
        }

        // Subject mismatch.
        let wrong_subject = sample_approval("Other for run", "Read metadata", valid_json);
        assert_eq!(
            AgentRequest::from_approval(&wrong_subject).unwrap_err(),
            Error::InvalidAgentRequest
        );

        // Purpose mismatch.
        let wrong_purpose = sample_approval("Build for run", "Other purpose", valid_json);
        assert_eq!(
            AgentRequest::from_approval(&wrong_purpose).unwrap_err(),
            Error::InvalidAgentRequest
        );
    }

    #[test]
    fn non_agent_or_other_handler_approvals_are_not_agent_requests() {
        let valid_json = r#"{"name":"Build","purpose":"Read metadata","mode":"run"}"#;
        let base = sample_approval("Build for run", "Read metadata", valid_json);
        assert!(is_agent_request(&base));

        let mut wrong_kind = base.clone();
        wrong_kind.kind = "secrets.use".into();
        assert!(!is_agent_request(&wrong_kind));

        let mut wrong_handler = base.clone();
        wrong_handler.handler = Some("other".into());
        assert!(!is_agent_request(&wrong_handler));

        let mut no_handler = base.clone();
        no_handler.handler = None;
        assert!(!is_agent_request(&no_handler));

        let mut wrong_via = base.clone();
        wrong_via.requester_via = "main".into();
        assert!(!is_agent_request(&wrong_via));

        let mut human_requester = base.clone();
        human_requester.requester = "human:cli".into();
        assert!(!is_agent_request(&human_requester));

        let mut bad_label = base.clone();
        bad_label.requester = "ai:bad label".into();
        assert!(!is_agent_request(&bad_label));
    }

    struct DirectInvokeAdapter {
        secrets: SecretsService,
        host: Host,
    }

    #[async_trait]
    impl Service for DirectInvokeAdapter {
        async fn event(self: Arc<Self>, _event: EventParams) {}

        async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
            let err = self
                .secrets
                .invoke(&self.host, &call, &out)
                .await
                .unwrap_err();
            assert_eq!(err, Error::HumanRequired);
            InvokeResult {
                exit_code: 1,
                result: Some(json!({ "code": err.code() })),
            }
        }

        async fn shutdown(self: Arc<Self>) {}
    }

    #[tokio::test]
    async fn direct_service_invoke_refuses_ai_actor_without_calling_host() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("session.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let sock_clone = sock_path.clone();

        let adapter_task = tokio::spawn(async move {
            run_session_on(&sock_clone, "test-token", "secrets", "0.5.0", |_, host| {
                DirectInvokeAdapter {
                    secrets: SecretsService::new(Err(Error::StateDirectory)),
                    host,
                }
            })
            .await
        });

        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut hello = String::new();
        reader.read_line(&mut hello).await.unwrap();
        assert!(hello.contains("test-token"));

        let mut frames = AsyncFrameReader::new(reader, Limits::PROTOCOL_1.max_line * 2);
        let init = Frame::request(
            1,
            method::INITIALIZE,
            &InitializeParams {
                protocols: vec![1],
                host: NameVersion {
                    name: "oxidepmd".into(),
                    version: "0.5.0".into(),
                },
                adapter: NameVersion {
                    name: "secrets".into(),
                    version: "0.5.0".into(),
                },
                kind: Kind::Service,
                grant: Grant {
                    level: HostLevel::Read,
                    scope: HostScope::OptedIn,
                },
                paths: InitPaths {
                    state: dir.path().to_string_lossy().into_owned(),
                },
                limits: Limits::PROTOCOL_1.for_initialize(),
            },
        )
        .unwrap();
        write.write_all(&init.encode()).await.unwrap();
        write.flush().await.unwrap();
        let Read::Frame(Frame::Response { id: 1, .. }) = frames.read_frame().await.unwrap() else {
            panic!("expected initialize response");
        };

        for (req_id, argv) in [
            (2u64, vec!["inbox".into()]),
            (3, vec!["inbox".into(), "show".into(), ID.into()]),
            (4, vec!["accept".into(), ID.into()]),
        ] {
            let invoke = Frame::request(
                req_id,
                method::COMMAND_INVOKE,
                &InvokeParams {
                    verb: "secrets".into(),
                    argv,
                    cwd: dir.path().to_string_lossy().into_owned(),
                    dry_run: false,
                    actor: ActorView {
                        class: "ai".into(),
                        label: "demo".into(),
                    },
                    tty: false,
                },
            )
            .unwrap();
            write.write_all(&invoke.encode()).await.unwrap();
            write.flush().await.unwrap();
            // Any host.request frame before the command.invoke response would fail this match.
            let Read::Frame(Frame::Response { id, result }) = frames.read_frame().await.unwrap()
            else {
                panic!("expected immediate invoke response without host calls");
            };
            assert_eq!(id, req_id);
            let reply: InvokeResult = oxidepm_adapter_proto::from_params(&result).unwrap();
            assert_eq!(reply.exit_code, 1);
            assert_eq!(reply.result.unwrap()["code"], "human_required");
        }

        let shutdown = Frame::request(5, method::SHUTDOWN, &json!({})).unwrap();
        write.write_all(&shutdown.encode()).await.unwrap();
        write.flush().await.unwrap();
        let _ = frames.read_frame().await;
        let _ = adapter_task.await.unwrap();
    }
}
