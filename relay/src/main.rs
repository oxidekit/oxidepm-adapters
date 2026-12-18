#![forbid(unsafe_code)]

mod inbox;
mod state;
mod tmux;

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use oxidepm_adapter_kit::actor::{require_human, require_live};
use oxidepm_adapter_kit::approval::ApprovalClient;
use oxidepm_adapter_kit::audit::audit_note;
use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};
use oxidepm_adapter_relay::{
    prepare, sanitize, valid_pane, valid_peer, Request, Target, DEFAULT_CAP, HARD_CAP,
};
use oxidepm_adapter_sdk::{run_with_host, Exit, Host, Output, Service};
use oxidepm_core::approval::{valid_id, ApprovalState};
use oxidepm_time::Timestamp;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use inbox::AgentPaste;
use state::{append_log, Pending, State, MAX_PENDING};
use tmux::{Expected, Tmux, SOCKET_ENV};

const KIND: &str = "relay.paste";
const PURPOSE: &str = "Check that the target terminal prompt is empty and focused on the expected agent before approving.";
const TTL: u64 = 300;
const USAGE: &str = "Usage: relay request --target %N --peer LABEL (--text TEXT | --file NAME) | send ID | inbox [--offset N] | inbox show ID | accept ID | status | cancel ID | outbox";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    expected: Vec<Expected>,
    peers: Vec<String>,
    #[serde(default = "default_cap")]
    max_bytes: usize,
}

fn default_cap() -> usize {
    DEFAULT_CAP
}

impl Config {
    fn load(state: &State) -> Result<Self, &'static str> {
        let bytes = state
            .config()
            .map_err(|_| "could not read relay config.toml")?;
        let text = std::str::from_utf8(&bytes).map_err(|_| "invalid relay config.toml")?;
        let config: Self = toml::from_str(text).map_err(|_| "invalid relay config.toml")?;
        if config.expected.is_empty()
            || !config.expected.iter().all(Expected::valid)
            || !config.peers.iter().all(|peer| valid_peer(peer))
            || !(1..=HARD_CAP).contains(&config.max_bytes)
        {
            return Err("invalid relay config.toml");
        }
        Ok(config)
    }
}

enum Source<'a> {
    Text(&'a str),
    File(&'a str),
}

fn request_args<'a>(args: &[&'a str]) -> Result<(&'a str, &'a str, Source<'a>), &'static str> {
    if args.len() != 6 {
        return Err(USAGE);
    }
    let (mut pane, mut peer, mut source) = (None, None, None);
    for pair in args.as_chunks::<2>().0 {
        match pair {
            ["--target", value] if pane.is_none() => pane = Some(*value),
            ["--peer", value] if peer.is_none() => peer = Some(*value),
            ["--text", value] if source.is_none() => source = Some(Source::Text(value)),
            ["--file", value] if source.is_none() => source = Some(Source::File(value)),
            _ => return Err(USAGE),
        }
    }
    Ok((pane.ok_or(USAGE)?, peer.ok_or(USAGE)?, source.ok_or(USAGE)?))
}

struct Reply {
    value: Value,
    error: Option<&'static str>,
}

impl From<Value> for Reply {
    fn from(value: Value) -> Self {
        Self { value, error: None }
    }
}

struct Relay {
    host: Host,
    state: Option<State>,
    tmux: Tmux,
    commands: Mutex<()>,
}

impl Relay {
    fn approvals(&self) -> ApprovalClient<'_> {
        ApprovalClient::new(&self.host, "relay")
    }

    async fn handle(self: &Arc<Self>, args: &[&str]) -> Result<Reply, String> {
        let tmux = &self.tmux;
        let state = self
            .state
            .as_ref()
            .ok_or("could not open private relay state")?;
        let _guard = self.commands.lock().await;
        match args {
            ["request", rest @ ..] => self.request(state, tmux, rest).await.map(Into::into),
            ["send", id] if valid_id(id) => self.send(state, tmux, id).await,
            ["inbox"] => inbox::list(&self.host, 0).await.map(Into::into),
            ["inbox", "--offset", offset] => {
                let offset = offset
                    .parse::<u32>()
                    .map_err(|_| "invalid inbox offset".to_owned())?;
                inbox::list(&self.host, offset).await.map(Into::into)
            }
            ["inbox", "show", id] if valid_id(id) => {
                self.inbox_show(state, tmux, id).await.map(Into::into)
            }
            ["accept", id] if valid_id(id) => self.accept(state, tmux, id).await,
            ["cancel", id] if valid_id(id) => self.cancel(state, id).await.map(Into::into),
            ["status"] => {
                let pending = self.collect_pending(state).await?;
                Ok(json!({"pending":pending}).into())
            }
            ["outbox"] => {
                let (files, truncated) = state
                    .list_outbox()
                    .map_err(|_| "could not list relay outbox")?;
                Ok(json!({"files":files, "truncated":truncated}).into())
            }
            _ => Err(USAGE.into()),
        }
    }

    async fn request(&self, state: &State, tmux: &Tmux, args: &[&str]) -> Result<Value, String> {
        let (pane, peer, source) = request_args(args)?;
        if !valid_pane(pane) || !valid_peer(peer) {
            return Err("invalid relay pane or peer".into());
        }
        let config = Config::load(state)?;
        if !config.peers.iter().any(|allowed| allowed == peer) {
            return Err("relay peer is not configured".into());
        }
        let file;
        let bytes = match source {
            Source::Text(text) => text.as_bytes(),
            Source::File(name) => {
                file = state.read_outbox(name, config.max_bytes).map_err(|error| {
                    if error.kind() == io::ErrorKind::FileTooLarge {
                        "relay input exceeds the byte limit"
                    } else {
                        "could not read the named relay outbox file"
                    }
                })?;
                &file
            }
        };
        let text = sanitize(bytes, config.max_bytes).map_err(|error| error.to_string())?;
        if state
            .pending_ids()
            .map_err(|_| "could not list pending relay requests")?
            .len()
            >= MAX_PENDING
        {
            return Err("too many pending relay requests".into());
        }
        let recipient = tmux.foreground(pane, &config.expected).await?;
        let target = Target {
            pane,
            endpoint: &tmux.endpoint,
            recipient: &recipient,
        };
        let mut request = Request::new(target, peer, text.as_bytes());
        request.limit = config.max_bytes;
        let prepared = prepare(request).map_err(|error| error.to_string())?;
        let sha256 = prepared.digest().to_owned();
        let bytes = text.len();
        let subject = subject(pane, peer, bytes);
        let log = state
            .open_log()
            .map_err(|_| "could not open the private relay log")?;
        let approvals = self.approvals();
        let approval = approvals
            .request(KIND, &subject, PURPOSE, &sha256, TTL)
            .await
            .map_err(|error| error.to_string())?;
        let id = approval.id;
        let pending = Pending {
            target: pane.into(),
            endpoint: tmux.endpoint.clone(),
            recipient,
            peer: peer.into(),
            text,
            expires_at: Timestamp::try_from(approval.expires_at)
                .map_err(|_| "approval expiry is out of range")?,
        };
        let sha12 = &sha256[..12];
        let row = json!({
            "event": "request", "id": id, "target": pane, "bytes": bytes,
            "sha256": sha256, "sha12": sha12
        });
        if state
            .write_pending(&id, &pending)
            .and_then(|()| append_log(&log, &row))
            .is_err()
        {
            let _ = state.remove_pending(&id);
            let _ = approvals.cancel(&id).await;
            return Err("could not record the relay request in private state".into());
        }
        self.note(format!(
            "relay request {id} pane {pane} bytes {bytes} sha256 {sha12}"
        ))
        .await;
        Ok(json!({"id":id, "sha256":sha256, "expires_at":approval.expires_at}))
    }

    async fn send(self: &Arc<Self>, state: &State, tmux: &Tmux, id: &str) -> Result<Reply, String> {
        let approvals = self.approvals();
        let approval = approvals
            .show(id)
            .await
            .map_err(|error| error.to_string())?;
        if approval.state != ApprovalState::Approved {
            if approval.state != ApprovalState::Pending {
                state
                    .remove_pending(id)
                    .map_err(|_| "could not clear the ended relay request")?;
            }
            return Err(format!("relay approval is {}", approval.state.as_str()));
        }
        let pending = state
            .pending(id)
            .map_err(|_| "could not read the pending relay request")?;
        let config = Config::load(state)?;
        if pending.endpoint != tmux.endpoint || !config.peers.contains(&pending.peer) {
            return Err("relay socket or peer does not match the current configuration".into());
        }

        let target = Target {
            pane: &pending.target,
            endpoint: &pending.endpoint,
            recipient: &pending.recipient,
        };
        let mismatch = "stored relay data does not match the approval digest";
        let text = pending.text.as_bytes();
        if sanitize(text, config.max_bytes).as_deref() != Ok(pending.text.as_str()) {
            return Err(mismatch.into());
        }
        let mut request = Request::new(target, &pending.peer, text);
        request.limit = config.max_bytes;
        let prepared = prepare(request).map_err(|_| mismatch)?;
        let sha256 = prepared.digest().to_owned();
        let subject = subject(target.pane, &pending.peer, text.len());
        if approval.kind != KIND
            || approval.subject != subject
            || approval.subject_sha256.as_deref() != Some(&sha256)
        {
            return Err(mismatch.into());
        }

        let log = state
            .open_log()
            .map_err(|_| "could not open the private relay log")?;
        approvals
            .consume(id, KIND, &subject, &sha256)
            .await
            .map_err(|error| error.to_string())?;
        let cleared = state.remove_pending(id).is_ok();
        let frame = prepared.frame().to_vec();
        let relay = self.clone();
        let id = id.to_owned();
        let pane = pending.target;
        let recipient = pending.recipient;
        // Once consumed, finish the bounded delivery attempt and record its outcome even if
        // the caller disconnects. There is never a retry against a consumed approval.
        tokio::spawn(async move {
            let tmux = &relay.tmux;
            let delivery = if cleared {
                tmux.paste(&pane, &recipient, &config.expected, &frame)
                    .await
            } else {
                Err("could not remove the consumed relay request")
            };
            let delivered = delivery.is_ok();
            let value = json!({"delivered":delivered, "entered":false, "sha256":sha256});
            let sha12 = &sha256[..12];
            let row = json!({
                "event": "delivery", "id": id, "delivered": delivered, "entered": false,
                "sha256": sha256, "sha12": sha12
            });
            let logged = append_log(&log, &row).is_ok();
            relay
                .note(format!(
                    "relay delivery {id} delivered {delivered} entered false sha256 {sha12}"
                ))
                .await;
            Reply {
                value,
                error: delivery
                    .err()
                    .or((!logged).then_some("could not record the relay delivery")),
            }
        })
        .await
        .map_err(|_| "relay delivery did not finish".into())
    }

    async fn inbox_show(&self, state: &State, tmux: &Tmux, id: &str) -> Result<Value, String> {
        let approval = inbox::show_approval(&self.host, id).await?;
        let (request, payload_sha256) = AgentPaste::from_approval(&approval)?;
        let config = Config::load(state)?;
        let sanitized = sanitize(request.text.as_bytes(), config.max_bytes);
        let foreground = tmux.foreground(&request.target, &config.expected).await;
        let foreground_ok = foreground.is_ok();
        let refusal = if !config.peers.contains(&request.peer) {
            Some("relay peer is not configured".to_owned())
        } else if let Err(error) = &sanitized {
            Some(error.to_string())
        } else if let Err(error) = foreground {
            Some(error.to_owned())
        } else {
            None
        };
        let (sanitized_bytes, sanitized_text) = match sanitized {
            Ok(text) => (text.len(), text),
            Err(_) => (0, String::new()),
        };
        Ok(json!({
            "id": approval.id,
            "state": approval.state,
            "requester": approval.requester,
            "expires_at": approval.expires_at,
            "target": request.target,
            "peer": request.peer,
            "sanitized_bytes": sanitized_bytes,
            "sanitized_text": sanitized_text,
            "payload_sha256": payload_sha256,
            "foreground_ok": foreground_ok,
            "allowed": refusal.is_none(),
            "refusal": refusal,
            "reminder": PURPOSE,
        }))
    }

    async fn accept(
        self: &Arc<Self>,
        state: &State,
        tmux: &Tmux,
        id: &str,
    ) -> Result<Reply, String> {
        let approval = inbox::show_approval(&self.host, id).await?;
        if approval.state != ApprovalState::Approved {
            return Err(format!("relay approval is {}", approval.state.as_str()));
        }
        if approval.expires_at <= Timestamp::now().into() {
            return Err("relay approval is expired".into());
        }
        let (request, payload_sha256) = AgentPaste::from_approval(&approval)?;
        let config = Config::load(state)?;
        if !config.peers.contains(&request.peer) {
            return Err("relay peer is not configured".into());
        }
        let sanitized = sanitize(request.text.as_bytes(), config.max_bytes)
            .map_err(|error| error.to_string())?;
        let recipient = tmux.foreground(&request.target, &config.expected).await?;
        let target = Target {
            pane: &request.target,
            endpoint: &tmux.endpoint,
            recipient: &recipient,
        };
        let mut paste_request = Request::new(target, &request.peer, sanitized.as_bytes());
        paste_request.limit = config.max_bytes;
        let prepared = prepare(paste_request).map_err(|error| error.to_string())?;
        let sha256 = prepared.digest().to_owned();
        let frame = prepared.frame().to_vec();
        let log = state
            .open_log()
            .map_err(|_| "could not open the private relay log")?;

        let consumed = inbox::consume_approval(&self.host, &approval, &payload_sha256).await?;
        let relay = self.clone();
        let id = consumed.id;
        let pane = request.target;
        let requester = consumed.requester;
        let decider = consumed.decider;
        // Once consumed, finish the bounded delivery attempt and record its outcome even if
        // the caller disconnects. There is never a retry against a consumed approval.
        tokio::spawn(async move {
            let tmux = &relay.tmux;
            let delivery = tmux
                .paste(&pane, &recipient, &config.expected, &frame)
                .await;
            let delivered = delivery.is_ok();
            let value = json!({
                "delivered": delivered,
                "entered": false,
                "sha256": sha256,
                "payload_sha256": payload_sha256,
                "requester": requester,
                "decider": decider,
            });
            let sha12 = &sha256[..12];
            let row = json!({
                "event": "delivery",
                "id": id,
                "delivered": delivered,
                "entered": false,
                "sha256": sha256,
                "sha12": sha12,
                "payload_sha256": payload_sha256,
                "requester": requester,
            });
            let logged = append_log(&log, &row).is_ok();
            relay
                .note(format!(
                    "relay delivery {id} delivered {delivered} entered false sha256 {sha12}"
                ))
                .await;
            Reply {
                value,
                error: delivery
                    .err()
                    .or((!logged).then_some("could not record the relay delivery")),
            }
        })
        .await
        .map_err(|_| "relay delivery did not finish".into())
    }

    async fn cancel(&self, state: &State, id: &str) -> Result<Value, String> {
        let approvals = self.approvals();
        let approval = approvals
            .show(id)
            .await
            .map_err(|error| error.to_string())?;
        if approval.kind != KIND {
            return Err("expected a relay approval".into());
        }
        state
            .remove_pending(id)
            .map_err(|_| "could not clear the relay request")?;
        if !matches!(
            approval.state,
            ApprovalState::Pending | ApprovalState::Approved
        ) {
            return Err(format!("relay approval is {}", approval.state.as_str()));
        }
        // The daemon accepts cancellation only while the approval is pending. Removing the
        // local message prevents delivery even when the approval has already been decided.
        if approval.state == ApprovalState::Pending {
            match approvals.cancel(id).await {
                Ok(_) => {}
                Err(error) if error.code() == Some("E_APPROVAL_CONFLICT") => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(json!({"id":id, "cancelled":true}))
    }

    async fn collect_pending(&self, state: &State) -> Result<Vec<Value>, String> {
        let mut pending = Vec::new();
        let approvals = self.approvals();
        for id in state
            .pending_ids()
            .map_err(|_| "could not list pending relay requests")?
        {
            if state
                .pending(&id)
                .is_ok_and(|entry| entry.expires_at > Timestamp::now())
            {
                match approvals.show(&id).await {
                    Ok(approval)
                        if matches!(
                            approval.state,
                            ApprovalState::Pending | ApprovalState::Approved
                        ) =>
                    {
                        pending.push(
                            json!({"id":id, "state":approval.state, "subject":approval.subject,
                            "sha256":approval.subject_sha256, "expires_at":approval.expires_at}),
                        );
                        continue;
                    }
                    Ok(_) => {}
                    Err(error) if error.code() == Some("E_APPROVAL_NOT_FOUND") => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            state
                .remove_pending(&id)
                .map_err(|_| "could not clear an ended relay request")?;
        }
        Ok(pending)
    }

    async fn note(&self, text: String) {
        let _ = tokio::time::timeout(Duration::from_secs(2), audit_note(&self.host, &text)).await;
    }
}

fn subject(pane: &str, peer: &str, bytes: usize) -> String {
    format!("paste {bytes} bytes to pane {pane} from {peer}")
}

struct Adapter {
    relay: Arc<Relay>,
    cleanup: tokio::task::JoinHandle<()>,
}

#[async_trait]
impl Service for Adapter {
    async fn event(self: Arc<Self>, _: EventParams) {}

    async fn invoke(self: Arc<Self>, call: InvokeParams, out: Output) -> InvokeResult {
        let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
        let response = match require_human(&call.actor).and_then(|()| require_live(&call)) {
            Ok(()) if call.verb == "relay" => self.relay.handle(&args).await,
            Ok(()) => Err(USAGE.into()),
            Err(error) => Err(error.to_string()),
        };
        match response {
            Ok(mut reply) => {
                if let Some(error) = reply.error {
                    reply.value["message"] = json!(error);
                    out.stderr(format!("{error}\n"));
                }
                out.stdout(format!("{}\n", reply.value));
                InvokeResult {
                    exit_code: i32::from(reply.error.is_some()),
                    result: Some(reply.value),
                }
            }
            Err(error) => {
                out.stderr(format!("{error}\n"));
                InvokeResult {
                    exit_code: 1,
                    result: Some(json!({"message":error})),
                }
            }
        }
    }

    async fn shutdown(self: Arc<Self>) {
        self.cleanup.abort();
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Some(tmux) = Tmux::from_env() else {
        eprintln!("Set {SOCKET_ENV} to the tmux server socket in the daemon environment.");
        std::process::exit(1);
    };
    let exit = run_with_host("relay", env!("CARGO_PKG_VERSION"), |init, host| {
        let relay = Arc::new(Relay {
            host,
            state: State::open(Path::new(&init.paths.state)).ok(),
            tmux,
            commands: Mutex::new(()),
        });
        let running = relay.clone();
        let cleanup = tokio::spawn(async move {
            let Some(state) = running.state.as_ref() else {
                return;
            };
            let mut ticks = tokio::time::interval(Duration::from_secs(10));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let _guard = running.commands.lock().await;
                let _ = running.collect_pending(state).await;
            }
        });
        Adapter { relay, cleanup }
    })
    .await;
    if let Exit::Refused(_) = exit {
        eprintln!("The relay service could not start.");
        std::process::exit(1);
    }
}
