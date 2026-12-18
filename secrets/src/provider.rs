//! Spawn-time secret resolution for daemon-to-adapter `provider.secret` requests.

use std::time::Duration;

use oxidepm_adapter_kit::approval::ApprovalClient;
use oxidepm_adapter_proto::codes;
use oxidepm_adapter_proto::messages::{
    ProviderSecretParams, ProviderSecretResult, MAX_SECRET_VALUE_BYTES, MIN_SECRET_VALUE_BYTES,
};
use oxidepm_adapter_proto::ErrorObject;
use oxidepm_adapter_sdk::Host;
use oxidepm_core::approval::ApprovalState;
use oxidepm_core::validate::check_app_name;
use oxidepm_time::Timestamp;

use crate::consume::is_immediate_refusal;
use crate::decide::{binding_digest, decide, Recipient, KIND};
use crate::policy::valid_name;
use crate::uses::{Batch, Uses};
use crate::{Error, Flow, Policy, SecretsService, Target};

/// Tight per-RPC timeout so resolution finishes well inside the daemon's 5 s budget.
const PROVIDER_RPC_TIMEOUT: Duration = Duration::from_secs(2);

fn denied() -> ErrorObject {
    ErrorObject::with_name(
        codes::rpc::SECRET_DENIED,
        codes::E_SECRET_DENIED,
        "secret denied",
    )
}

fn unknown() -> ErrorObject {
    ErrorObject::with_name(
        codes::rpc::SECRET_UNKNOWN,
        codes::E_SECRET_UNKNOWN,
        "secret unknown",
    )
}

fn batch_matches_app(batch: &Batch, reference: &str, app_name: &str, app_id: u32) -> bool {
    batch.name == reference
        && matches!(
            &batch.target,
            Recipient::App { name, id }
                if name == app_name && id.is_none_or(|bound_id| bound_id == app_id)
        )
}

impl SecretsService {
    /// Resolve a secret reference for an app launch after confirming policy, registered app
    /// identity and tags, and a single unambiguous approved grant.
    pub async fn resolve_secret(
        &self,
        host: &Host,
        params: ProviderSecretParams,
    ) -> Result<ProviderSecretResult, ErrorObject> {
        if !valid_name(&params.reference)
            || params.app_id == 0
            || check_app_name(&params.app_name).is_err()
        {
            return Err(denied());
        }

        let state = self.state.as_ref().map_err(|_| denied())?;
        let flow = Flow {
            state,
            host,
            approvals: ApprovalClient::new(host, "secrets"),
        };

        let _guard = self.flow.lock().await;
        let mut uses = Uses::load(state).map_err(|_| denied())?;
        if !matches!(
            tokio::time::timeout(PROVIDER_RPC_TIMEOUT, flow.reconcile_claims(&mut uses)).await,
            Ok(Ok(()))
        ) {
            return Err(denied());
        }
        if uses.prune_expired() && uses.save(state).is_err() {
            return Err(denied());
        }

        let policy = Policy::load(state).map_err(|_| denied())?;
        let Some(entry) = policy.entry(&params.reference) else {
            let _ = flow
                .record(
                    &mut uses,
                    format!(
                        "provider unknown: {} for {}",
                        params.reference, params.app_name
                    ),
                )
                .await;
            return Err(unknown());
        };

        let app_recipient = Recipient::App {
            name: params.app_name.clone(),
            id: Some(params.app_id),
        };
        let app = match app_recipient
            .app_info_within(host, PROVIDER_RPC_TIMEOUT)
            .await
        {
            Ok(Some(app)) if app.id == params.app_id && app.name == params.app_name => app,
            _ => {
                let _ = flow
                    .record(
                        &mut uses,
                        format!(
                            "provider denied: {} for {}",
                            params.reference, params.app_name
                        ),
                    )
                    .await;
                return Err(denied());
            }
        };

        // Invalidate any matching batches whose policy binding drifted since request.
        let mut index = uses.batches.len();
        while index > 0 {
            index -= 1;
            if !batch_matches_app(
                &uses.batches[index],
                &params.reference,
                &params.app_name,
                params.app_id,
            ) {
                continue;
            }
            let drifted = binding_digest(
                &policy,
                &uses.batches[index].name,
                &uses.batches[index].target,
            )
            .as_ref()
                != Some(&uses.batches[index].digest);
            if drifted {
                let batch = uses.batches.remove(index);
                let first_id = batch
                    .grants
                    .first()
                    .map(|grant| grant.id.as_str())
                    .unwrap_or("unknown");
                let _ = flow
                    .record(
                        &mut uses,
                        format!("policy changed: {} (approval {first_id})", batch.name),
                    )
                    .await;
                for grant in &batch.grants {
                    let _ = tokio::time::timeout(
                        PROVIDER_RPC_TIMEOUT,
                        flow.approvals.cancel(&grant.id),
                    )
                    .await;
                }
            }
        }

        let tags: Vec<&str> = app.tags.iter().map(String::as_str).collect();
        if !policy.allows(
            &params.reference,
            &entry.purpose,
            Target::App {
                name: &app.name,
                tags: &tags,
            },
        ) {
            let _ = flow
                .record(
                    &mut uses,
                    format!(
                        "provider denied: {} for {}",
                        params.reference, params.app_name
                    ),
                )
                .await;
            return Err(denied());
        }

        let mut candidates: Vec<(usize, usize)> = Vec::new();
        for (batch_index, batch) in uses.batches.iter().enumerate() {
            if !batch_matches_app(batch, &params.reference, &params.app_name, params.app_id) {
                continue;
            }
            // A pre-registration approval (id == None) must still be authorized by an explicit
            // app-name rule; a @tag rule never makes an unbound pre-registration approval valid.
            if matches!(batch.target, Recipient::App { id: None, .. })
                && decide(&policy, &batch.name, None, &batch.target, None).is_err()
            {
                continue;
            }
            if batch.grants.iter().any(|grant| grant.claiming) {
                let _ = flow
                    .record(
                        &mut uses,
                        format!(
                            "provider denied: {} for {}",
                            params.reference, params.app_name
                        ),
                    )
                    .await;
                return Err(denied());
            }
            let mut order: Vec<usize> = (0..batch.grants.len()).collect();
            order.sort_by_key(|&index| (batch.grants[index].expires, index));
            let mut earliest: Option<usize> = None;
            for grant_index in order {
                let grant = &batch.grants[grant_index];
                let approval =
                    match tokio::time::timeout(PROVIDER_RPC_TIMEOUT, flow.show(batch, grant)).await
                    {
                        Ok(Ok(approval)) => approval,
                        Ok(Err(Error::UnknownGrant)) => continue,
                        _ => {
                            let _ = flow
                                .record(
                                    &mut uses,
                                    format!(
                                        "provider denied: {} for {}",
                                        params.reference, params.app_name
                                    ),
                                )
                                .await;
                            return Err(denied());
                        }
                    };
                if approval.state == ApprovalState::Approved
                    && approval.expires_at > Timestamp::now()
                {
                    earliest = Some(grant_index);
                    break;
                }
            }
            if let Some(grant_index) = earliest {
                candidates.push((batch_index, grant_index));
            }
        }

        let (batch_index, grant_index) = match candidates.as_slice() {
            [only] => *only,
            [] => {
                let _ = flow
                    .record(
                        &mut uses,
                        format!(
                            "provider denied: {} for {}",
                            params.reference, params.app_name
                        ),
                    )
                    .await;
                return Err(denied());
            }
            _ => {
                let _ = flow
                    .record(
                        &mut uses,
                        format!(
                            "provider denied (ambiguous): {} for {}",
                            params.reference, params.app_name
                        ),
                    )
                    .await;
                return Err(denied());
            }
        };

        // Read and validate the secret value BEFORE consuming the approval so backend or wire
        // bounds errors leave the approval unused.
        let secret = match policy.read_envfile(
            &params.reference,
            &entry.purpose,
            Target::App {
                name: &app.name,
                tags: &tags,
            },
        ) {
            Ok(secret) => secret,
            Err(_) => {
                let _ = flow
                    .record(
                        &mut uses,
                        format!(
                            "provider backend failed: {} for {}",
                            params.reference, params.app_name
                        ),
                    )
                    .await;
                return Err(denied());
            }
        };
        let valid_wire_value = (MIN_SECRET_VALUE_BYTES..=MAX_SECRET_VALUE_BYTES)
            .contains(&secret.len())
            && !secret.bytes().contains(&0)
            && std::str::from_utf8(secret.bytes()).is_ok();
        if !valid_wire_value {
            drop(secret);
            let _ = flow
                .record(
                    &mut uses,
                    format!(
                        "provider backend failed: {} for {}",
                        params.reference, params.app_name
                    ),
                )
                .await;
            return Err(denied());
        }

        // Record durable claiming intent, consume the approval atomically once, and record the use.
        uses.batches[batch_index].grants[grant_index].claiming = true;
        if uses.save(state).is_err() {
            drop(secret);
            return Err(denied());
        }
        let grant_id = uses.batches[batch_index].grants[grant_index].id.clone();
        let subject = uses.batches[batch_index].subject();
        let digest = uses.batches[batch_index].digest.clone();
        let consumed = tokio::time::timeout(
            PROVIDER_RPC_TIMEOUT,
            flow.approvals.consume(&grant_id, KIND, &subject, &digest),
        )
        .await;
        match consumed {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                if is_immediate_refusal(&error) {
                    uses.batches[batch_index].grants[grant_index].claiming = false;
                    let _ = uses.save(state);
                }
                drop(secret);
                let _ = flow
                    .record(
                        &mut uses,
                        format!(
                            "provider denied: {} for {}",
                            params.reference, params.app_name
                        ),
                    )
                    .await;
                return Err(denied());
            }
            Err(_) => {
                drop(secret);
                let _ = flow
                    .record(
                        &mut uses,
                        format!(
                            "provider denied: {} for {}",
                            params.reference, params.app_name
                        ),
                    )
                    .await;
                return Err(denied());
            }
        }
        if flow
            .record_claim(&mut uses, batch_index, grant_index)
            .await
            .is_err()
        {
            drop(secret);
            return Err(denied());
        }

        let Some(value) = secret.into_utf8_string() else {
            return Err(denied());
        };
        Ok(ProviderSecretResult { value })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use async_trait::async_trait;
    use oxidepm_adapter_proto::limits::Limits;
    use oxidepm_adapter_proto::manifest::Kind;
    use oxidepm_adapter_proto::messages::{
        method, EventParams, Grant as ProtoGrant, InitPaths, InitializeParams, InvokeParams,
        InvokeResult, NameVersion,
    };
    use oxidepm_adapter_proto::permissions::{HostLevel, HostScope};
    use oxidepm_adapter_proto::{AsyncFrameReader, Frame, Read};
    use oxidepm_adapter_sdk::{run_session_on, Host, Output, Service};
    use oxidepm_core::approval::Approval;
    use oxidepm_time::SignedDuration;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    use super::*;
    use crate::uses::{Batch, Grant};
    use crate::State;

    const GRANT_ID: &str = "apr_0123456789abcdef0123456789abcdef";

    struct DirectProviderAdapter {
        secrets: SecretsService,
        host: Host,
    }

    #[async_trait]
    impl Service for DirectProviderAdapter {
        async fn event(self: Arc<Self>, _event: EventParams) {}

        async fn invoke(self: Arc<Self>, _call: InvokeParams, _out: Output) -> InvokeResult {
            InvokeResult {
                exit_code: 0,
                result: None,
            }
        }

        async fn provider_secret(
            self: Arc<Self>,
            params: ProviderSecretParams,
        ) -> Result<ProviderSecretResult, ErrorObject> {
            self.secrets.resolve_secret(&self.host, params).await
        }

        async fn shutdown(self: Arc<Self>) {}
    }

    fn write_state_policy(state: &State, apps: &str, min_length: usize) -> String {
        let dir = state.path().to_str().unwrap();
        let text = format!(
            "[secret.\"DB.Token\"]\nbackend = \"envfile\"\nkey = \"{dir}/values.env#TOKEN\"\npurpose = \"Database token\"\napps = {apps}\nmin_length = {min_length}\n"
        );
        state.write_private("policy.toml", text.as_bytes()).unwrap();
        text
    }

    async fn with_mock_daemon<F, Fut>(state_dir: &Path, body: F)
    where
        F: FnOnce(
            AsyncFrameReader<BufReader<tokio::net::unix::OwnedReadHalf>>,
            tokio::net::unix::OwnedWriteHalf,
        ) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let sock_path = state_dir.join("provider-session.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let sock_clone = sock_path.clone();
        let state_owned = state_dir.to_path_buf();

        let adapter_task = tokio::spawn(async move {
            run_session_on(&sock_clone, "test-token", "secrets", "0.5.0", |_, host| {
                DirectProviderAdapter {
                    secrets: SecretsService::new(State::open(&state_owned)),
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
                grant: ProtoGrant {
                    level: HostLevel::Read,
                    scope: HostScope::OptedIn,
                },
                paths: InitPaths {
                    state: state_dir.to_string_lossy().into_owned(),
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

        body(frames, write).await;
        let _ = adapter_task.await.unwrap();
    }

    async fn send_frame(write: &mut tokio::net::unix::OwnedWriteHalf, frame: &Frame) {
        write.write_all(&frame.encode()).await.unwrap();
        write.flush().await.unwrap();
    }

    #[tokio::test]
    async fn invalid_params_and_unknown_reference_return_expected_codes() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        write_state_policy(&state, "[\"api\"]", 6);
        state
            .write_private("values.env", b"TOKEN=abcdef-123456\n")
            .unwrap();

        with_mock_daemon(dir.path(), |mut frames, mut write| async move {
            // Invalid params fail closed with E_SECRET_DENIED without calling host.
            for (req_id, params) in [
                (
                    2u64,
                    ProviderSecretParams {
                        reference: "bad/ref".into(),
                        app_id: 7,
                        app_name: "api".into(),
                    },
                ),
                (
                    3,
                    ProviderSecretParams {
                        reference: "DB.Token".into(),
                        app_id: 0,
                        app_name: "api".into(),
                    },
                ),
                (
                    4,
                    ProviderSecretParams {
                        reference: "DB.Token".into(),
                        app_id: 7,
                        app_name: "bad app".into(),
                    },
                ),
            ] {
                send_frame(
                    &mut write,
                    &Frame::request(req_id, method::PROVIDER_SECRET, &params).unwrap(),
                )
                .await;
                let Read::Frame(Frame::Error { id, error }) = frames.read_frame().await.unwrap()
                else {
                    panic!("expected error frame for invalid params");
                };
                assert_eq!(id, req_id);
                assert_eq!(error.code, codes::rpc::SECRET_DENIED);
                assert_eq!(error.name(), Some(codes::E_SECRET_DENIED));
            }

            // Unknown reference returns E_SECRET_UNKNOWN after recording audit note.
            send_frame(
                &mut write,
                &Frame::request(
                    5,
                    method::PROVIDER_SECRET,
                    &ProviderSecretParams {
                        reference: "No.Such.Ref".into(),
                        app_id: 7,
                        app_name: "api".into(),
                    },
                )
                .unwrap(),
            )
            .await;
            loop {
                match frames.read_frame().await.unwrap() {
                    Read::Frame(Frame::Request {
                        id,
                        method: m,
                        params,
                    }) if m == method::HOST_AUDIT_NOTE => {
                        assert_eq!(params["text"], "provider unknown: No.Such.Ref for api");
                        send_frame(&mut write, &Frame::response(id, &json!({})).unwrap()).await;
                    }
                    Read::Frame(Frame::Error { id: 5, error }) => {
                        assert_eq!(error.code, codes::rpc::SECRET_UNKNOWN);
                        assert_eq!(error.name(), Some(codes::E_SECRET_UNKNOWN));
                        break;
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }

            send_frame(
                &mut write,
                &Frame::request(6, method::SHUTDOWN, &json!({})).unwrap(),
            )
            .await;
            let _ = frames.read_frame().await;
        })
        .await;
    }

    #[tokio::test]
    async fn overlong_value_fails_closed_without_consuming_and_bounds_pass() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        write_state_policy(&state, "[\"api\"]", 6);
        let policy = Policy::load(&state).unwrap();
        let target = Recipient::App {
            name: "api".into(),
            id: Some(7),
        };
        let digest = binding_digest(&policy, "DB.Token", &target).unwrap();
        let expires = Timestamp::now() + SignedDuration::from_mins(5);
        let mut uses = Uses::default();
        uses.batches.push(Batch {
            name: "DB.Token".into(),
            target,
            digest: digest.clone(),
            total: 2,
            used: 0,
            grants: vec![
                Grant {
                    id: GRANT_ID.into(),
                    expires,
                    claiming: false,
                },
                Grant {
                    id: "apr_fedcba9876543210fedcba9876543210".into(),
                    expires: expires + SignedDuration::from_secs(10),
                    claiming: false,
                },
            ],
        });
        uses.save(&state).unwrap();

        let overlong = "x".repeat(MAX_SECRET_VALUE_BYTES + 1);
        state
            .write_private("values.env", format!("TOKEN={overlong}\n").as_bytes())
            .unwrap();

        let digest_clone = digest.clone();
        let state_path = dir.path().to_path_buf();
        with_mock_daemon(dir.path(), |mut frames, mut write| async move {
            let make_approval = |id: &str, state: ApprovalState, exp: Timestamp| Approval {
                id: id.into(),
                requester: "adapter:secrets".into(),
                requester_via: "adapter".into(),
                kind: KIND.into(),
                subject: "DB.Token for api".into(),
                subject_sha256: Some(digest_clone.clone()),
                purpose: "Database token".into(),
                state,
                created_at: Timestamp::now() - SignedDuration::from_secs(5),
                expires_at: exp,
                decider: Some("human:cli".into()),
                decided_at: Some(Timestamp::now()),
                decision_note: None,
                consumed_at: (state == ApprovalState::Consumed).then(Timestamp::now),
                handler: None,
                payload: None,
            };

            // 1. Overlong value (> 8192 bytes): refused, approval NOT consumed.
            send_frame(
                &mut write,
                &Frame::request(
                    2,
                    method::PROVIDER_SECRET,
                    &ProviderSecretParams {
                        reference: "DB.Token".into(),
                        app_id: 7,
                        app_name: "api".into(),
                    },
                )
                .unwrap(),
            )
            .await;
            loop {
                match frames.read_frame().await.unwrap() {
                    Read::Frame(Frame::Request {
                        id,
                        method: m,
                        params,
                    }) if m == method::HOST_REQUEST => {
                        let req = &params["request"];
                        let reply: Value = match req["type"].as_str() {
                            Some("show") => json!({
                                "type": "show",
                                "app": { "spec": { "id": 7, "name": "api", "tags": [] } }
                            }),
                            Some("approval.show") => {
                                let aid = req["id"].as_str().unwrap();
                                let exp = if aid == GRANT_ID {
                                    expires
                                } else {
                                    expires + SignedDuration::from_secs(10)
                                };
                                json!({
                                    "type": "approval",
                                    "approval": make_approval(aid, ApprovalState::Approved, exp),
                                })
                            }
                            Some("approval.consume") => {
                                panic!("must not consume approval when value exceeds 8192 bytes");
                            }
                            other => panic!("unexpected host request: {other:?}"),
                        };
                        send_frame(
                            &mut write,
                            &Frame::response(id, &json!({ "response": reply })).unwrap(),
                        )
                        .await;
                    }
                    Read::Frame(Frame::Request { id, method: m, .. })
                        if m == method::HOST_AUDIT_NOTE =>
                    {
                        send_frame(&mut write, &Frame::response(id, &json!({})).unwrap()).await;
                    }
                    Read::Frame(Frame::Error { id: 2, error }) => {
                        assert_eq!(error.code, codes::rpc::SECRET_DENIED);
                        assert_eq!(error.name(), Some(codes::E_SECRET_DENIED));
                        break;
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }

            // 2. Exact upper bound (8192 bytes) and lower bound (6 bytes) succeed and consume once each.
            let state = State::open(&state_path).unwrap();
            for (req_id, expected_id, val) in [
                (3u64, GRANT_ID, "a".repeat(MAX_SECRET_VALUE_BYTES)),
                (
                    4u64,
                    "apr_fedcba9876543210fedcba9876543210",
                    "b".repeat(MIN_SECRET_VALUE_BYTES),
                ),
            ] {
                state
                    .write_private("values.env", format!("TOKEN={val}\n").as_bytes())
                    .unwrap();
                send_frame(
                    &mut write,
                    &Frame::request(
                        req_id,
                        method::PROVIDER_SECRET,
                        &ProviderSecretParams {
                            reference: "DB.Token".into(),
                            app_id: 7,
                            app_name: "api".into(),
                        },
                    )
                    .unwrap(),
                )
                .await;
                let mut consumed_id = None;
                loop {
                    match frames.read_frame().await.unwrap() {
                        Read::Frame(Frame::Request {
                            id,
                            method: m,
                            params,
                        }) if m == method::HOST_REQUEST => {
                            let req = &params["request"];
                            let reply: Value = match req["type"].as_str() {
                                Some("show") => json!({
                                    "type": "show",
                                    "app": { "spec": { "id": 7, "name": "api", "tags": [] } }
                                }),
                                Some("approval.show") => {
                                    let aid = req["id"].as_str().unwrap();
                                    let exp = if aid == GRANT_ID {
                                        expires
                                    } else {
                                        expires + SignedDuration::from_secs(10)
                                    };
                                    json!({
                                        "type": "approval",
                                        "approval": make_approval(aid, ApprovalState::Approved, exp),
                                    })
                                }
                                Some("approval.consume") => {
                                    let aid = req["id"].as_str().unwrap();
                                    consumed_id = Some(aid.to_owned());
                                    let exp = if aid == GRANT_ID {
                                        expires
                                    } else {
                                        expires + SignedDuration::from_secs(10)
                                    };
                                    json!({
                                        "type": "approval",
                                        "approval": make_approval(aid, ApprovalState::Consumed, exp),
                                    })
                                }
                                other => panic!("unexpected host request: {other:?}"),
                            };
                            send_frame(
                                &mut write,
                                &Frame::response(id, &json!({ "response": reply })).unwrap(),
                            )
                            .await;
                        }
                        Read::Frame(Frame::Request { id, method: m, .. })
                            if m == method::HOST_AUDIT_NOTE =>
                        {
                            send_frame(&mut write, &Frame::response(id, &json!({})).unwrap()).await;
                        }
                        Read::Frame(Frame::Response { id, result }) if id == req_id => {
                            let parsed: ProviderSecretResult =
                                oxidepm_adapter_proto::from_params(&result).unwrap();
                            assert_eq!(parsed.value, val);
                            break;
                        }
                        other => panic!("unexpected frame: {other:?}"),
                    }
                }
                assert_eq!(consumed_id.as_deref(), Some(expected_id));
            }

            send_frame(
                &mut write,
                &Frame::request(5, method::SHUTDOWN, &json!({})).unwrap(),
            )
            .await;
            let _ = frames.read_frame().await;
        })
        .await;
    }

    #[tokio::test]
    async fn pre_registration_unbound_approval_is_not_satisfied_by_tag_rule() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        write_state_policy(&state, "[\"@prod\"]", 6);
        state
            .write_private("values.env", b"TOKEN=sample-tag-secret\n")
            .unwrap();
        let policy = Policy::load(&state).unwrap();
        // Construct a pre-registration (id: None) batch matching the current policy digest,
        // simulating an unbound batch that should still fail because policy only has @prod.
        let target = Recipient::App {
            name: "api".into(),
            id: None,
        };
        let digest = binding_digest(&policy, "DB.Token", &target).unwrap();
        let expires = Timestamp::now() + SignedDuration::from_mins(5);
        let mut uses = Uses::default();
        uses.batches.push(Batch {
            name: "DB.Token".into(),
            target,
            digest,
            total: 1,
            used: 0,
            grants: vec![Grant {
                id: GRANT_ID.into(),
                expires,
                claiming: false,
            }],
        });
        uses.save(&state).unwrap();

        with_mock_daemon(dir.path(), |mut frames, mut write| async move {
            send_frame(
                &mut write,
                &Frame::request(
                    2,
                    method::PROVIDER_SECRET,
                    &ProviderSecretParams {
                        reference: "DB.Token".into(),
                        app_id: 7,
                        app_name: "api".into(),
                    },
                )
                .unwrap(),
            )
            .await;
            loop {
                match frames.read_frame().await.unwrap() {
                    Read::Frame(Frame::Request {
                        id,
                        method: m,
                        params,
                    }) if m == method::HOST_REQUEST => {
                        let req = &params["request"];
                        assert_eq!(req["type"], "show", "must not even inspect approval");
                        let reply = json!({
                            "type": "show",
                            "app": { "spec": { "id": 7, "name": "api", "tags": ["prod"] } }
                        });
                        send_frame(
                            &mut write,
                            &Frame::response(id, &json!({ "response": reply })).unwrap(),
                        )
                        .await;
                    }
                    Read::Frame(Frame::Request { id, method: m, .. })
                        if m == method::HOST_AUDIT_NOTE =>
                    {
                        send_frame(&mut write, &Frame::response(id, &json!({})).unwrap()).await;
                    }
                    Read::Frame(Frame::Error { id: 2, error }) => {
                        assert_eq!(error.code, codes::rpc::SECRET_DENIED);
                        assert_eq!(error.name(), Some(codes::E_SECRET_DENIED));
                        break;
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }

            send_frame(
                &mut write,
                &Frame::request(3, method::SHUTDOWN, &json!({})).unwrap(),
            )
            .await;
            let _ = frames.read_frame().await;
        })
        .await;
    }

    #[tokio::test]
    async fn reconcile_recovers_stuck_claiming_approved_and_orphaned_grants() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        write_state_policy(&state, "[\"api\"]", 6);
        state
            .write_private("values.env", b"TOKEN=recovered-secret-val\n")
            .unwrap();
        let policy = Policy::load(&state).unwrap();
        let target = Recipient::App {
            name: "api".into(),
            id: Some(7),
        };
        let digest = binding_digest(&policy, "DB.Token", &target).unwrap();
        let expires = Timestamp::now() + SignedDuration::from_mins(5);
        let orphan_id = "apr_11111111111111111111111111111111";
        let mut uses = Uses::default();
        uses.batches.push(Batch {
            name: "DB.Token".into(),
            target: target.clone(),
            digest: digest.clone(),
            total: 1,
            used: 0,
            grants: vec![Grant {
                id: orphan_id.into(),
                expires,
                claiming: true,
            }],
        });
        uses.batches.push(Batch {
            name: "DB.Token".into(),
            target,
            digest: digest.clone(),
            total: 1,
            used: 0,
            grants: vec![Grant {
                id: GRANT_ID.into(),
                expires,
                claiming: true,
            }],
        });
        uses.save(&state).unwrap();

        let digest_clone = digest.clone();
        let state_path = dir.path().to_path_buf();
        with_mock_daemon(dir.path(), |mut frames, mut write| async move {
            let make_approval = |id: &str, approval_state: ApprovalState| Approval {
                id: id.into(),
                requester: "adapter:secrets".into(),
                requester_via: "adapter".into(),
                kind: KIND.into(),
                subject: "DB.Token for api".into(),
                subject_sha256: Some(digest_clone.clone()),
                purpose: "Database token".into(),
                state: approval_state,
                created_at: Timestamp::now() - SignedDuration::from_secs(5),
                expires_at: expires,
                decider: Some("human:cli".into()),
                decided_at: Some(Timestamp::now()),
                decision_note: None,
                consumed_at: (approval_state == ApprovalState::Consumed).then(Timestamp::now),
                handler: None,
                payload: None,
            };

            // First call: orphan_id returns E_APPROVAL_NOT_FOUND, GRANT_ID is Approved,
            // then consume returns an immediate daemon refusal (E_RATE_LIMITED) which must
            // clear claiming=false on disk.
            send_frame(
                &mut write,
                &Frame::request(
                    2,
                    method::PROVIDER_SECRET,
                    &ProviderSecretParams {
                        reference: "DB.Token".into(),
                        app_id: 7,
                        app_name: "api".into(),
                    },
                )
                .unwrap(),
            )
            .await;
            loop {
                match frames.read_frame().await.unwrap() {
                    Read::Frame(Frame::Request {
                        id,
                        method: m,
                        params,
                    }) if m == method::HOST_REQUEST => {
                        let req = &params["request"];
                        let reply: Value = match req["type"].as_str() {
                            Some("show") => json!({
                                "type": "show",
                                "app": { "spec": { "id": 7, "name": "api", "tags": [] } }
                            }),
                            Some("approval.show") => match req["id"].as_str() {
                                Some(aid) if aid == orphan_id => json!({
                                    "type": "error",
                                    "code": "E_APPROVAL_NOT_FOUND",
                                }),
                                Some(aid) if aid == GRANT_ID => json!({
                                    "type": "approval",
                                    "approval": make_approval(GRANT_ID, ApprovalState::Approved),
                                }),
                                other => panic!("unexpected approval.show id: {other:?}"),
                            },
                            Some("approval.consume") => json!({
                                "type": "error",
                                "code": "E_RATE_LIMITED",
                            }),
                            other => panic!("unexpected host request: {other:?}"),
                        };
                        send_frame(
                            &mut write,
                            &Frame::response(id, &json!({ "response": reply })).unwrap(),
                        )
                        .await;
                    }
                    Read::Frame(Frame::Request { id, method: m, .. })
                        if m == method::HOST_AUDIT_NOTE =>
                    {
                        send_frame(&mut write, &Frame::response(id, &json!({})).unwrap()).await;
                    }
                    Read::Frame(Frame::Error { id: 2, error }) => {
                        assert_eq!(error.code, codes::rpc::SECRET_DENIED);
                        break;
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }

            // Orphan must be gone and remaining grant must have claiming == false.
            let persisted = Uses::load(&State::open(&state_path).unwrap()).unwrap();
            assert_eq!(persisted.batches.len(), 1);
            assert_eq!(persisted.batches[0].grants.len(), 1);
            assert_eq!(persisted.batches[0].grants[0].id, GRANT_ID);
            assert!(!persisted.batches[0].grants[0].claiming);

            // Second call succeeds and consumes GRANT_ID cleanly.
            send_frame(
                &mut write,
                &Frame::request(
                    3,
                    method::PROVIDER_SECRET,
                    &ProviderSecretParams {
                        reference: "DB.Token".into(),
                        app_id: 7,
                        app_name: "api".into(),
                    },
                )
                .unwrap(),
            )
            .await;
            loop {
                match frames.read_frame().await.unwrap() {
                    Read::Frame(Frame::Request {
                        id,
                        method: m,
                        params,
                    }) if m == method::HOST_REQUEST => {
                        let req = &params["request"];
                        let reply: Value = match req["type"].as_str() {
                            Some("show") => json!({
                                "type": "show",
                                "app": { "spec": { "id": 7, "name": "api", "tags": [] } }
                            }),
                            Some("approval.show") => json!({
                                "type": "approval",
                                "approval": make_approval(GRANT_ID, ApprovalState::Approved),
                            }),
                            Some("approval.consume") => json!({
                                "type": "approval",
                                "approval": make_approval(GRANT_ID, ApprovalState::Consumed),
                            }),
                            other => panic!("unexpected host request: {other:?}"),
                        };
                        send_frame(
                            &mut write,
                            &Frame::response(id, &json!({ "response": reply })).unwrap(),
                        )
                        .await;
                    }
                    Read::Frame(Frame::Request { id, method: m, .. })
                        if m == method::HOST_AUDIT_NOTE =>
                    {
                        send_frame(&mut write, &Frame::response(id, &json!({})).unwrap()).await;
                    }
                    Read::Frame(Frame::Response { id: 3, result }) => {
                        let parsed: ProviderSecretResult =
                            oxidepm_adapter_proto::from_params(&result).unwrap();
                        assert_eq!(parsed.value, "recovered-secret-val");
                        break;
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }

            send_frame(
                &mut write,
                &Frame::request(4, method::SHUTDOWN, &json!({})).unwrap(),
            )
            .await;
            let _ = frames.read_frame().await;
        })
        .await;
    }

    #[tokio::test]
    async fn provider_secret_large_batch_stops_at_first_approved_grant() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        write_state_policy(&state, "[\"api\"]", 6);
        state
            .write_private("values.env", b"TOKEN=batch-secret-value\n")
            .unwrap();
        let policy = Policy::load(&state).unwrap();
        let target = Recipient::App {
            name: "api".into(),
            id: Some(7),
        };
        let digest = binding_digest(&policy, "DB.Token", &target).unwrap();
        let base_expires = Timestamp::now() + SignedDuration::from_mins(5);
        // Place grants in reverse expiry order so the earliest-expiring grant is last in the Vec.
        let count = 150usize;
        let grants: Vec<Grant> = (0..count)
            .rev()
            .map(|i| Grant {
                id: format!("apr_{i:032x}"),
                expires: base_expires + SignedDuration::from_secs(i as i64),
                claiming: false,
            })
            .collect();
        let earliest_id = format!("apr_{:032x}", 0usize);
        let mut uses = Uses::default();
        uses.batches.push(Batch {
            name: "DB.Token".into(),
            target,
            digest: digest.clone(),
            total: count as u32,
            used: 0,
            grants,
        });
        uses.save(&state).unwrap();

        let digest_clone = digest.clone();
        with_mock_daemon(dir.path(), |mut frames, mut write| async move {
            let mut show_calls = 0usize;
            let mut consumed_id = None;
            send_frame(
                &mut write,
                &Frame::request(
                    2,
                    method::PROVIDER_SECRET,
                    &ProviderSecretParams {
                        reference: "DB.Token".into(),
                        app_id: 7,
                        app_name: "api".into(),
                    },
                )
                .unwrap(),
            )
            .await;
            loop {
                match frames.read_frame().await.unwrap() {
                    Read::Frame(Frame::Request {
                        id,
                        method: m,
                        params,
                    }) if m == method::HOST_REQUEST => {
                        let req = &params["request"];
                        let reply: Value = match req["type"].as_str() {
                            Some("show") => json!({
                                "type": "show",
                                "app": { "spec": { "id": 7, "name": "api", "tags": [] } }
                            }),
                            Some("approval.show") => {
                                show_calls += 1;
                                let aid = req["id"].as_str().unwrap();
                                let idx = usize::from_str_radix(&aid[4..], 16).unwrap();
                                let exp = base_expires + SignedDuration::from_secs(idx as i64);
                                json!({
                                    "type": "approval",
                                    "approval": Approval {
                                        id: aid.into(),
                                        requester: "adapter:secrets".into(),
                                        requester_via: "adapter".into(),
                                        kind: KIND.into(),
                                        subject: "DB.Token for api".into(),
                                        subject_sha256: Some(digest_clone.clone()),
                                        purpose: "Database token".into(),
                                        state: ApprovalState::Approved,
                                        created_at: Timestamp::now() - SignedDuration::from_secs(5),
                                        expires_at: exp,
                                        decider: Some("human:cli".into()),
                                        decided_at: Some(Timestamp::now()),
                                        decision_note: None,
                                        consumed_at: None,
                                        handler: None,
                                        payload: None,
                                    },
                                })
                            }
                            Some("approval.consume") => {
                                let aid = req["id"].as_str().unwrap();
                                consumed_id = Some(aid.to_owned());
                                let idx = usize::from_str_radix(&aid[4..], 16).unwrap();
                                let exp = base_expires + SignedDuration::from_secs(idx as i64);
                                json!({
                                    "type": "approval",
                                    "approval": Approval {
                                        id: aid.into(),
                                        requester: "adapter:secrets".into(),
                                        requester_via: "adapter".into(),
                                        kind: KIND.into(),
                                        subject: "DB.Token for api".into(),
                                        subject_sha256: Some(digest_clone.clone()),
                                        purpose: "Database token".into(),
                                        state: ApprovalState::Consumed,
                                        created_at: Timestamp::now() - SignedDuration::from_secs(5),
                                        expires_at: exp,
                                        decider: Some("human:cli".into()),
                                        decided_at: Some(Timestamp::now()),
                                        decision_note: None,
                                        consumed_at: Some(Timestamp::now()),
                                        handler: None,
                                        payload: None,
                                    },
                                })
                            }
                            other => panic!("unexpected host request: {other:?}"),
                        };
                        send_frame(
                            &mut write,
                            &Frame::response(id, &json!({ "response": reply })).unwrap(),
                        )
                        .await;
                    }
                    Read::Frame(Frame::Request { id, method: m, .. })
                        if m == method::HOST_AUDIT_NOTE =>
                    {
                        send_frame(&mut write, &Frame::response(id, &json!({})).unwrap()).await;
                    }
                    Read::Frame(Frame::Response { id: 2, result }) => {
                        let parsed: ProviderSecretResult =
                            oxidepm_adapter_proto::from_params(&result).unwrap();
                        assert_eq!(parsed.value, "batch-secret-value");
                        break;
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }

            assert_eq!(show_calls, 1, "expected O(1) approval.show calls");
            assert_eq!(consumed_id.as_deref(), Some(earliest_id.as_str()));

            send_frame(
                &mut write,
                &Frame::request(3, method::SHUTDOWN, &json!({})).unwrap(),
            )
            .await;
            let _ = frames.read_frame().await;
        })
        .await;
    }
}
