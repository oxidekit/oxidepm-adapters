//! Human-only inspection of private secret policy.
#![forbid(unsafe_code)]

mod envfile;
mod policy;
mod state;

use std::fmt;

use oxidepm_adapter_kit::actor::require_human;
use oxidepm_adapter_proto::{manifest::VerbTier, messages::ActorView};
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
            Self::HumanRequired => "Only a human actor may inspect secret policy.",
            Self::InvalidCommand => "Expected status, list, or policy check.",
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

    const fn tier(&self) -> VerbTier {
        match self {
            Self::Status | Self::List | Self::Check => VerbTier::Caution,
        }
    }
}

pub struct SecretsService {
    state: Result<State, Error>,
}

impl SecretsService {
    pub fn new(state: Result<State, Error>) -> Self {
        Self { state }
    }

    pub fn handle(&self, actor: &ActorView, args: &[&str]) -> Result<Value, Error> {
        require_human(actor).map_err(|_| Error::HumanRequired)?;
        let command = Command::parse(args)?;
        debug_assert_eq!(command.tier(), VerbTier::Caution);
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
}

#[cfg(test)]
mod tests {
    use oxidepm_adapter_kit::manifest_check::{assert_guarded_manifest, Allowances};
    use oxidepm_adapter_proto::manifest::{Manifest, VerbMode};
    use oxidepm_adapter_proto::permissions::{HostScope, NetworkMode, SpawnMode};

    use super::*;

    #[test]
    fn complete_command_policy_matches_manifest() {
        let manifest = Manifest::parse(include_bytes!("../manifest.json")).unwrap();
        assert_guarded_manifest(
            concat!(env!("CARGO_MANIFEST_DIR"), "/manifest.json"),
            Allowances::default(),
        );
        let [verb] = manifest.provides.verbs.as_slice() else {
            panic!("expected one verb")
        };
        assert_eq!(verb.name, "secrets");
        assert_eq!(verb.mode, VerbMode::Relayed);
        assert!(!verb.writes && verb.dry_run);
        for argv in [&["status"][..], &["list"], &["policy", "check"]] {
            assert_eq!(Command::parse(argv).unwrap().tier(), verb.tier);
        }
        assert!(manifest.provides.serves.is_empty());
        let permissions = manifest.permissions;
        assert_eq!(permissions.host.scope, HostScope::OptedIn);
        assert_eq!(permissions.fs.read, ["$STATE"]);
        assert_eq!(permissions.fs.write, ["$STATE"]);
        assert_eq!(permissions.network.mode, NetworkMode::None);
        assert_eq!(permissions.spawn.mode, SpawnMode::None);
        assert!(permissions.events.is_empty());
        assert!(permissions.connect_env_socket.is_empty());
    }
}
