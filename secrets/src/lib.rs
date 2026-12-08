//! Human-only policy and approval accounting for named secrets.
#![forbid(unsafe_code)]

mod approve;
mod confine;
mod consume;
mod decide;
mod envfile;
mod exec;
mod inbox;
mod policy;
mod provider;
mod request;
mod rotate;
mod state;
mod uses;

use std::fmt;
use std::time::Duration;

use oxidepm_adapter_kit::actor::{require_human, require_live};
use oxidepm_adapter_kit::approval::{ApprovalClient, ApprovalError};
use oxidepm_adapter_kit::audit::audit_note;
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_sdk::{Host, Output};
use oxidepm_core::approval::{valid_id, ApprovalState};
use tokio::sync::Mutex;

use crate::uses::Uses;

use serde_json::{json, Value};

pub use envfile::{BackendError, Secret};
pub use policy::{Policy, Target};
pub use state::State;

pub const MAX_FILE_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    StateDirectory,
    PolicyMissing,
    PolicyFile,
    PolicyTooLarge,
    InvalidPolicy,
    HumanRequired,
    InvalidCommand,
    LiveRequired,
    Denied(&'static str),
    UsesFile,
    ApprovalUnavailable,
    ApprovalRate,
    UnknownGrant,
    NotApproved(ApprovalState),
    Binding,
    PolicyChanged,
    AppUnavailable,
    ClaimInProgress,
    ExecRefused,
    Backend(BackendError),
    RunDirectory,
    Confinement,
    StartFailed,
    RotationsFile,
    RotateWrite,
    InvalidAgentRequest,
}

impl Error {
    pub const fn code(self) -> &'static str {
        match self {
            Self::StateDirectory => "state_directory",
            Self::PolicyMissing => "policy_missing",
            Self::PolicyFile => "policy_file",
            Self::PolicyTooLarge => "policy_too_large",
            Self::InvalidPolicy => "invalid_policy",
            Self::HumanRequired => "human_required",
            Self::InvalidCommand => "invalid_command",
            Self::LiveRequired => "live_required",
            Self::Denied(_) => "denied",
            Self::UsesFile => "uses_file",
            Self::ApprovalUnavailable => "approval_unavailable",
            Self::ApprovalRate => "approval_rate",
            Self::UnknownGrant => "unknown_grant",
            Self::NotApproved(_) => "not_approved",
            Self::Binding => "approval_binding",
            Self::PolicyChanged => "policy_changed",
            Self::AppUnavailable => "app_unavailable",
            Self::ClaimInProgress => "claim_in_progress",
            Self::ExecRefused => "exec_refused",
            Self::Backend(error) => error.code(),
            Self::RunDirectory => "run_directory",
            Self::Confinement => "confinement_unavailable",
            Self::StartFailed => "start_failed",
            Self::RotationsFile => "rotations_file",
            Self::RotateWrite => "rotate_write",
            Self::InvalidAgentRequest => "invalid_agent_request",
        }
    }

    fn from_approval(error: ApprovalError) -> Self {
        match error.code() {
            Some("E_RATE_LIMITED") => Self::ApprovalRate,
            Some("E_APPROVAL_NOT_FOUND") => Self::UnknownGrant,
            _ => Self::ApprovalUnavailable,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::StateDirectory => "The private state directory is unavailable.",
            Self::PolicyMissing => "The private policy file is missing.",
            Self::PolicyFile => {
                "The policy must be a readable owner-owned regular file with mode 0600."
            }
            Self::PolicyTooLarge => "The policy exceeds 64 KiB.",
            Self::InvalidPolicy => "The policy contains invalid or ambiguous rules.",
            Self::HumanRequired => "Only a human actor may run secrets commands.",
            Self::InvalidCommand => "Expected status, list, policy check, request NAME --purpose TEXT (--app APP | --run) [--ttl SECS] [--count N], use ID, cancel ID, rotate NAME [--ttl SECS], rotate-apply ID, inbox [--offset N], inbox show ID, or accept ID.",
            Self::LiveRequired => "This command requires a live invocation.",
            Self::Denied(reason) => reason,
            Self::UsesFile => "The private use records are unavailable.",
            Self::ApprovalUnavailable => "The approval operation did not succeed.",
            Self::ApprovalRate => "The approval inbox rate limit was reached. Try again later.",
            Self::UnknownGrant => "No active secret request has that approval ID.",
            Self::NotApproved(state) => return write!(out, "The approval is {}.", state.as_str()),
            Self::Binding => "The approval does not match the secret request.",
            Self::PolicyChanged => "The policy changed since the request.",
            Self::AppUnavailable => "The app identity could not be checked.",
            Self::ClaimInProgress => "An earlier claim in this request is still being resolved.",
            Self::ExecRefused => {
                "The policy command must be a compiled (ELF) executable at its resolved absolute path that only root or this user can change."
            }
            Self::Backend(error) => return error.fmt(out),
            Self::RunDirectory => "The private run directory is unavailable.",
            Self::Confinement => {
                "This system cannot confine the approved command, so it was not started. The approval was not used."
            }
            Self::StartFailed => "The approved command could not be started. The approval was used.",
            Self::RotationsFile => "The private rotation records are unavailable.",
            Self::RotateWrite => "The rotated secret file could not be written.",
            Self::InvalidAgentRequest => {
                "The agent secret request is invalid or does not match its approval."
            }
        })
    }
}

impl std::error::Error for Error {}

enum Command {
    Status,
    List,
    Check,
}

impl Command {
    fn parse(args: &[&str]) -> Result<Self, Error> {
        match args {
            ["status"] => Ok(Self::Status),
            ["list"] => Ok(Self::List),
            ["policy", "check"] => Ok(Self::Check),
            _ => Err(Error::InvalidCommand),
        }
    }
}

pub struct SecretsService {
    state: Result<State, Error>,
    flow: Mutex<()>,
}

impl SecretsService {
    pub fn new(state: Result<State, Error>) -> Self {
        Self {
            state,
            flow: Mutex::new(()),
        }
    }

    pub fn check_actor(&self, actor: &ActorView) -> Result<(), Error> {
        require_human(actor).map_err(|_| Error::HumanRequired)
    }

    pub fn handle(&self, actor: &ActorView, args: &[&str]) -> Result<Value, Error> {
        self.check_actor(actor)?;
        let command = Command::parse(args)?;
        let policy = Policy::load(self.state.as_ref().map_err(|error| *error)?)?;
        Ok(match command {
            Command::Status => {
                json!({ "policy_sha256": policy.digest(), "entries": policy.count() })
            }
            Command::List => policy.metadata(),
            Command::Check => {
                json!({ "valid": true, "policy_sha256": policy.digest(), "entries": policy.count() })
            }
        })
    }

    /// Run a live or approval command. Output of an approved command goes to `out`.
    pub async fn invoke(
        &self,
        host: &Host,
        call: &InvokeParams,
        out: &Output,
    ) -> Result<Value, Error> {
        self.check_actor(&call.actor)?;
        let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
        match args.as_slice() {
            ["inbox"] | ["inbox", "--offset", _] | ["inbox", "show", _] => {
                let state = self.state.as_ref().map_err(|error| *error)?;
                let flow = Flow {
                    state,
                    host,
                    approvals: ApprovalClient::new(host, "secrets"),
                };
                return match args.as_slice() {
                    ["inbox"] => flow.inbox(0).await,
                    ["inbox", "--offset", value] => {
                        let offset = value.parse::<u32>().map_err(|_| Error::InvalidCommand)?;
                        flow.inbox(offset).await
                    }
                    ["inbox", "show", id] => flow.inbox_show(id).await,
                    _ => Err(Error::InvalidCommand),
                };
            }
            ["status"] | ["rotate", _, ..] => {}
            ["request", _, ..] | ["use" | "cancel" | "rotate-apply" | "accept", _] => {
                require_live(call).map_err(|_| Error::LiveRequired)?;
            }
            _ => return self.handle(&call.actor, &args),
        }
        let state = self.state.as_ref().map_err(|error| *error)?;
        let flow = Flow {
            state,
            host,
            approvals: ApprovalClient::new(host, "secrets"),
        };
        let _guard = self.flow.lock().await;
        let mut uses = Uses::load(state)?;
        if !call.dry_run {
            flow.reconcile_claims(&mut uses).await?;
        }
        if uses.prune_expired() && !call.dry_run {
            uses.save(state)?;
        }
        match args.as_slice() {
            ["status"] => flow.status(&uses).await,
            ["request", name, options @ ..] => flow.request(&mut uses, name, options).await,
            ["use", id] => flow.consume_once(&mut uses, id, out).await,
            ["cancel", id] => flow.cancel(&mut uses, id).await,
            ["rotate", name, options @ ..] => {
                flow.rotate(&mut uses, name, options, call.dry_run, out)
                    .await
            }
            ["rotate-apply", id] => flow.rotate_apply(&mut uses, id).await,
            ["accept", id] => flow.accept_agent_request(&mut uses, id, out).await,
            _ => Err(Error::InvalidCommand),
        }
    }
}

pub(crate) struct Flow<'a> {
    state: &'a State,
    host: &'a Host,
    approvals: ApprovalClient<'a>,
}

impl Flow<'_> {
    async fn record(&self, uses: &mut Uses, note: String) -> Result<(), Error> {
        uses.note(note.clone());
        let saved = uses.save(self.state);
        self.notify(&note).await;
        saved
    }

    async fn notify(&self, note: &str) {
        // The daemon records a generic event. The detailed note is private state.
        let _ = tokio::time::timeout(Duration::from_secs(2), audit_note(self.host, note)).await;
    }
}

fn audit_id(id: &str) -> &str {
    if valid_id(id) {
        id
    } else {
        "invalid ID"
    }
}

#[cfg(test)]
mod tests {
    use oxidepm_adapter_kit::manifest_check::{assert_guarded_manifest, Allowances};
    use oxidepm_adapter_proto::manifest::{Manifest, VerbMode, VerbTier};
    use oxidepm_adapter_proto::permissions::{Enforce, HostScope, NetworkMode, SpawnMode};

    #[test]
    fn complete_command_policy_matches_manifest() {
        let manifest = Manifest::parse(include_bytes!("../manifest.json")).unwrap();
        // The policy names the program an approved run starts, so spawning cannot be limited
        // to a fixed list and the sandbox cannot report it as enforced.
        assert_guarded_manifest(
            concat!(env!("CARGO_MANIFEST_DIR"), "/manifest.json"),
            Allowances {
                required_enforcement: &[Enforce::FsRead, Enforce::FsWrite, Enforce::Network],
                ..Allowances::default()
            },
        );
        let [verb] = manifest.provides.verbs.as_slice() else {
            panic!("expected one verb")
        };
        assert_eq!(verb.name, "secrets");
        assert_eq!(verb.mode, VerbMode::Relayed);
        assert!(verb.writes && verb.dry_run);
        assert_eq!(verb.tier, VerbTier::Caution);
        assert!(!manifest.ai_driven);
        assert_eq!(manifest.provides.serves, ["provider.secret"]);
        assert_eq!(manifest.min_daemon.to_string(), "0.5.0");
        let permissions = manifest.permissions;
        assert_eq!(permissions.host.scope, HostScope::OptedIn);
        assert_eq!(permissions.fs.read, ["$STATE"]);
        assert_eq!(permissions.fs.write, ["$STATE"]);
        assert_eq!(permissions.network.mode, NetworkMode::None);
        assert_eq!(permissions.spawn.mode, SpawnMode::Any);
        assert!(permissions.spawn.names.is_empty());
        assert!(permissions.env_pass.is_empty());
        assert!(manifest.description.contains("ANY program"));
        assert!(permissions.events.is_empty());
        assert!(permissions.connect_env_socket.is_empty());
    }
}
