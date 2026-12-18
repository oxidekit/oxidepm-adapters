//! Private privilege rule drafts and operator approval.
#![forbid(unsafe_code)]

mod audit;
mod deny;
mod generated;
mod inbox;
mod proposal;
mod receipt;
mod request;
mod rule;
mod shape;

use std::io;
use std::path::{self, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use generated::Generated;
use oxidepm_adapter_kit::actor::{require_human, require_live};
use oxidepm_adapter_kit::scrub::clean_line;
use oxidepm_adapter_kit::state::StateDir;
use oxidepm_adapter_proto::manifest::VerbTier;
use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::Host;
use rule::{Config, Rule, Rules};
use serde_json::{json, Value};
use tokio::sync::Mutex;

const CONFIG: &str = "commands.json";
const STORE: &str = "rules.json";
const MAX_STATE_BYTES: usize = 256 * 1024;
const MAX_RULES: usize = 32;
const PASSWORD_WARNING: &str = "This feature is worthless while an agent can read your sudo password or terminal, or run as you.";

type Fault = (&'static str, &'static str);
const COMMAND: Fault = (
    "invalid_command",
    "Expected list, add, remove, generate, explain, proposals, adopt, inbox, accept, request, check, attest, audit, or status.",
);
const STATE: Fault = (
    "state_unavailable",
    "Private draft state is unavailable or invalid.",
);
const CONFIG_ERROR: Fault = (
    "invalid_config",
    "The private command configuration is unavailable or invalid.",
);
const UNKNOWN: Fault = (
    "unknown_entry",
    "The exact command entry or draft does not exist.",
);
const CHANGED: Fault = (
    "changed_entry",
    "An active draft no longer matches the command configuration.",
);
const INVALID_NOTE: Fault = (
    "invalid_note",
    "The label or reason is empty, too long, or contains unsupported text.",
);
const EXPIRY: Fault = (
    "invalid_expiry",
    "Use an RFC 3339 expiry within the next 30 days.",
);

#[derive(Clone, Copy)]
enum Command<'a> {
    List,
    Add {
        id: &'a str,
        tag: &'a str,
        reason: &'a str,
        expires: &'a str,
    },
    Remove(&'a str),
    Generate,
    Explain(&'a str),
    Proposals,
    Adopt {
        name: &'a str,
        tag: &'a str,
    },
    Inbox {
        offset: u32,
    },
    InboxShow(&'a str),
    Accept {
        id: &'a str,
        tag: &'a str,
    },
    Request(&'a str),
    Check(&'a str),
    Attest {
        digest: &'a str,
        note: &'a str,
    },
    Audit {
        json: bool,
    },
    Status,
}

impl<'a> Command<'a> {
    fn parse(argv: &'a [String]) -> Result<Self, Fault> {
        let args: Vec<_> = argv.iter().map(String::as_str).collect();
        match args.as_slice() {
            ["list"] => Ok(Self::List),
            ["add", id, "--tag", tag, "--reason", reason, "--expires", expires] => Ok(Self::Add {
                id,
                tag,
                reason,
                expires,
            }),
            ["remove", id] => Ok(Self::Remove(id)),
            ["generate"] => Ok(Self::Generate),
            ["explain", id] => Ok(Self::Explain(id)),
            ["proposals"] => Ok(Self::Proposals),
            ["adopt", name, "--tag", tag] => Ok(Self::Adopt { name, tag }),
            ["inbox"] => Ok(Self::Inbox { offset: 0 }),
            ["inbox", "--offset", offset] => offset
                .parse::<u32>()
                .map(|offset| Self::Inbox { offset })
                .map_err(|_| COMMAND),
            ["inbox", "show", id] => Ok(Self::InboxShow(id)),
            ["accept", id, "--tag", tag] => Ok(Self::Accept { id, tag }),
            ["request"] => Ok(Self::Request("install generated rules")),
            ["request", "--purpose", purpose] => Ok(Self::Request(purpose)),
            ["check", id] => Ok(Self::Check(id)),
            ["attest", digest] => Ok(Self::Attest { digest, note: "" }),
            ["attest", digest, "--note", note] => Ok(Self::Attest { digest, note }),
            ["audit"] => Ok(Self::Audit { json: false }),
            ["audit", "--json"] => Ok(Self::Audit { json: true }),
            ["status"] => Ok(Self::Status),
            _ => Err(COMMAND),
        }
    }

    const fn policy(self) -> (VerbTier, bool) {
        match self {
            Self::List
            | Self::Explain(_)
            | Self::Proposals
            | Self::Inbox { .. }
            | Self::InboxShow(_)
            | Self::Status => (VerbTier::Caution, false),
            Self::Add { .. }
            | Self::Remove(_)
            | Self::Generate
            | Self::Adopt { .. }
            | Self::Accept { .. }
            | Self::Request(_)
            | Self::Check(_)
            | Self::Attest { .. }
            | Self::Audit { .. } => (VerbTier::Caution, true),
        }
    }
}

pub struct DraftService {
    state_path: PathBuf,
    state: Result<StateDir, Fault>,
    lock: Mutex<()>,
    host: Option<Host>,
    audit_settings: Result<audit::Settings, Fault>,
}

impl DraftService {
    pub fn new(state_path: PathBuf) -> Self {
        let state_path = path::absolute(&state_path).unwrap_or(state_path);
        let state = StateDir::open(&state_path).map_err(|_| STATE);
        if state.is_ok() {
            let _ = StateDir::open(state_path.join("proposals"));
        }
        let audit_settings = state
            .as_ref()
            .map_err(|error| *error)
            .and_then(audit::Settings::load);
        Self {
            state_path,
            state,
            lock: Mutex::new(()),
            host: None,
            audit_settings,
        }
    }

    pub fn with_host(state_path: PathBuf, host: Host) -> Self {
        let mut service = Self::new(state_path);
        service.host = Some(host);
        service
    }

    pub fn audit_interval(&self) -> Option<Duration> {
        self.audit_settings.ok().map(audit::Settings::interval)
    }

    pub async fn audit_tick(&self, now: DateTime<Utc>) {
        let _lock = self.lock.lock().await;
        if let (Ok(state), Ok(settings)) = (&self.state, self.audit_settings) {
            let _ = audit::run(state, settings, now);
        }
    }

    pub async fn handle(&self, call: &InvokeParams, now: DateTime<Utc>) -> InvokeResult {
        match self.handle_result(call, now).await {
            Ok(value) => InvokeResult {
                exit_code: 0,
                result: Some(value),
            },
            Err((code, message)) => InvokeResult {
                exit_code: 1,
                result: Some(json!({ "code": code, "message": message })),
            },
        }
    }

    async fn handle_result(&self, call: &InvokeParams, now: DateTime<Utc>) -> Result<Value, Fault> {
        require_human(&call.actor)
            .map_err(|_| ("human_required", "Only a human actor may run this command."))?;
        if call.verb != "privilege-rules" {
            return Err(COMMAND);
        }
        let command = Command::parse(&call.argv)?;
        let (tier, writes) = command.policy();
        debug_assert_eq!(tier, VerbTier::Caution);
        if writes {
            require_live(call).map_err(|_| {
                (
                    "live_required",
                    "This command cannot change state during a dry run.",
                )
            })?;
        }

        let _lock = self.lock.lock().await;
        let state = self.state.as_ref().map_err(|error| *error)?;
        match command {
            Command::Proposals => return proposal::list(&self.state_path.join("proposals")),
            Command::Inbox { offset } => return inbox::list(self.approval_host()?, offset).await,
            Command::InboxShow(id) => {
                return inbox::show(self.approval_host()?, state, id, now).await;
            }
            Command::Accept { id, tag } => {
                return inbox::accept(self.approval_host()?, state, id, tag, now).await;
            }
            Command::Check(id) => {
                return request::check(self.approval_host()?, state, &self.state_path, id, now)
                    .await;
            }
            Command::Attest { digest, note } => {
                return receipt::attest(state, &self.state_path, digest, note, now);
            }
            Command::Audit { json } => {
                let report = audit::run(state, self.audit_settings?, now)?;
                return Ok(if json {
                    report
                } else {
                    audit::display(report, true)
                });
            }
            Command::Status => {
                self.audit_settings?;
                return audit::status(state, now).map(|report| audit::display(report, false));
            }
            _ => {}
        }
        let mut rules = Rules::load(state)?;
        match command {
            Command::List => Ok(
                json!({ "rules": rules.0.values().map(|rule| rule.metadata(now)).collect::<Vec<_>>() }),
            ),
            Command::Add {
                id,
                tag,
                reason,
                expires,
            } => {
                let expires = parse_rule_expiry(expires, now)?;
                if !rule::valid_note(tag, 64) || !rule::valid_note(reason, 200) {
                    return Err(INVALID_NOTE);
                }
                let config = Config::load(state)?;
                let command = config.find(id).ok_or(UNKNOWN)?;
                if rules.0.len() == MAX_RULES
                    || rules.0.contains_key(id)
                    || rules
                        .0
                        .values()
                        .any(|rule| rule.command.same_action(command))
                {
                    return Err(proposal::EXISTS);
                }
                let rule = Rule {
                    grantee: config.grantee.clone(),
                    command: command.clone(),
                    tag: tag.into(),
                    reason: reason.into(),
                    expires,
                    proposal: None,
                    approval_id: None,
                };
                let result = rule.metadata(now);
                rules.0.insert(id.to_string(), rule);
                rules.save(state)?;
                Ok(result)
            }
            Command::Remove(id) => {
                let removed = rules.0.remove(id).ok_or(UNKNOWN)?;
                rules.save(state)?;
                Ok(removed.metadata(now))
            }
            Command::Generate => {
                let config = Config::load(state)?;
                let generated = Generated::new(&config, &rules, now, false)?;
                let path = generated.save(state, &self.state_path)?;
                Ok(generated.metadata(&path))
            }
            Command::Proposals
            | Command::Inbox { .. }
            | Command::InboxShow(_)
            | Command::Accept { .. }
            | Command::Check(_)
            | Command::Attest { .. }
            | Command::Audit { .. }
            | Command::Status => unreachable!("handled before loading rules"),
            Command::Adopt { name, tag } => {
                let (metadata, digest) = proposal::adopt(
                    state,
                    &self.state_path.join("proposals"),
                    &mut rules,
                    name,
                    tag,
                    now,
                )?;
                if let Some(host) = &self.host {
                    request::note(host, "adopt", rules.0.len(), Some(&digest)).await;
                }
                Ok(metadata)
            }
            Command::Request(purpose) => {
                let host = self.approval_host()?;
                let config = Config::load(state)?;
                let generated = Generated::new(&config, &rules, now, true)?;
                request::request(host, state, &self.state_path, generated, purpose).await
            }
            Command::Explain(id) => {
                let rule = rules.0.get(id).ok_or(UNKNOWN)?;
                Ok(json!({
                    "id": rule.command.id,
                    "grantee": rule.grantee,
                    "run_as": rule.command.run_as,
                    "program": rule.command.program,
                    "args": rule.command.args,
                    "expires": rule.expires,
                    "reason": clean_line(&rule.reason, 200),
                    "expired": rule.expires <= now,
                    "validation": "unvalidated",
                    "scope": "The draft names one grantee, one run-as user and the listed command arguments."
                }))
            }
        }
    }

    fn approval_host(&self) -> Result<&Host, Fault> {
        self.host
            .as_ref()
            .ok_or(("approval_unavailable", "The approval host is unavailable."))
    }
}

fn is_missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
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
        assert_eq!(verb.name, "privilege-rules");
        assert_eq!(verb.tier, VerbTier::Caution);
        assert_eq!(verb.mode, VerbMode::Relayed);
        assert!(verb.writes && verb.dry_run);
        let permissions = manifest.permissions;
        assert_eq!(permissions.host.scope, HostScope::OptedIn);
        assert_eq!(permissions.fs.read, ["$STATE"]);
        assert_eq!(permissions.fs.write, ["$STATE"]);
        assert_eq!(permissions.network.mode, NetworkMode::None);
        assert_eq!(permissions.spawn.mode, SpawnMode::None);
        assert!(permissions.events.is_empty());
        assert!(permissions.connect_env_socket.is_empty());
        let cases: &[(&[&str], bool)] = &[
            (&["list"], false),
            (
                &[
                    "add",
                    "ID",
                    "--tag",
                    "tag",
                    "--reason",
                    "reason",
                    "--expires",
                    "expiry",
                ],
                true,
            ),
            (&["remove", "ID"], true),
            (&["generate"], true),
            (&["explain", "ID"], false),
            (&["proposals"], false),
            (&["adopt", "name", "--tag", "label"], true),
            (&["inbox"], false),
            (&["inbox", "--offset", "0"], false),
            (&["inbox", "show", "id"], false),
            (&["accept", "id", "--tag", "tag"], true),
            (&["request"], true),
            (&["request", "--purpose", "purpose"], true),
            (&["check", "id"], true),
            (&["attest", "digest"], true),
            (&["attest", "digest", "--note", "note"], true),
            (&["audit"], true),
            (&["audit", "--json"], true),
            (&["status"], false),
        ];
        for (argv, writes) in cases {
            let argv = argv
                .iter()
                .map(|arg| (*arg).to_string())
                .collect::<Vec<_>>();
            assert_eq!(
                Command::parse(&argv).unwrap().policy(),
                (verb.tier, *writes)
            );
        }
    }

    #[tokio::test]
    async fn draft_service_refuses_ai_actor_for_inbox_and_accept() {
        let temp = tempfile::tempdir().unwrap();
        let service = DraftService::new(temp.path().into());
        let now: DateTime<Utc> = "2030-01-01T00:00:00Z".parse().unwrap();
        let id = "apr_0123456789abcdef0123456789abcdef";
        for argv in [
            vec!["inbox"],
            vec!["inbox", "--offset", "0"],
            vec!["inbox", "show", id],
            vec!["accept", id, "--tag", "ops"],
        ] {
            let reply = service
                .handle(
                    &InvokeParams {
                        verb: "privilege-rules".into(),
                        argv: argv.into_iter().map(str::to_owned).collect(),
                        cwd: "/".into(),
                        actor: oxidepm_adapter_proto::messages::ActorView {
                            class: "ai".into(),
                            label: "demo".into(),
                        },
                        dry_run: false,
                        tty: false,
                    },
                    now,
                )
                .await;
            assert_eq!(reply.exit_code, 1);
            assert_eq!(reply.result.unwrap()["code"], "human_required");
        }
    }

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn try_at(secs: i64, nanos: u32) -> Option<DateTime<Utc>> {
        DateTime::from_timestamp(secs, nanos)
    }

    fn parts(time: DateTime<Utc>) -> (i64, u32) {
        (time.timestamp(), time.timestamp_subsec_nanos())
    }

    #[test]
    fn rule_expiry_reads_with_the_strict_rfc3339_profile_and_30_day_bound() {
        let fixed_now = try_at(1_796_906_000, 0).unwrap();
        for &(text, strict, _) in cases::TIMESTAMP_CASES {
            let now = strict
                .and_then(|(s, _)| try_at(s - 60, 0))
                .unwrap_or(fixed_now);
            let got = parse_rule_expiry(text, now).ok().map(parts);
            assert_eq!(got, strict, "case {text:?}");
        }
        for &(text, strict, _) in cases::LEAP_SECOND_CASES {
            let Some((want_s, _)) = strict else {
                assert!(parse_rule_expiry(text, fixed_now).is_err(), "leap {text:?}");
                continue;
            };
            let now = try_at(want_s - 60, 0).unwrap();
            let (s, n) = parts(parse_rule_expiry(text, now).unwrap());
            assert_eq!(s, want_s, "leap {text:?}");
            assert!(n >= 999_999_999, "leap {text:?} nanos={n}");
        }
        for &(text, strict, _) in cases::FAR_CASES {
            let now = strict
                .and_then(|(s, _)| try_at(s - 60, 0))
                .unwrap_or(fixed_now);
            let got = parse_rule_expiry(text, now).ok().map(parts);
            if got.is_some() {
                assert_eq!(got, strict, "far {text:?}");
            }
        }

        // Exact 30-day window bounds (2026-12-10T12:34:56Z -> 2027-01-09T12:34:56Z)
        let base = try_at(1_796_906_096, 0).unwrap();
        assert!(parse_rule_expiry("2026-12-10T12:34:56Z", base).is_err());
        assert!(parse_rule_expiry("2026-12-10T12:34:56.000000001Z", base).is_ok());
        assert!(parse_rule_expiry("2027-01-09T12:34:56Z", base).is_ok());
        assert!(parse_rule_expiry("2027-01-09T12:34:56.000000001Z", base).is_err());
    }
}

fn parse_rule_expiry(raw: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, Fault> {
    let expires = DateTime::parse_from_rfc3339(raw)
        .map_err(|_| EXPIRY)?
        .with_timezone(&Utc);
    if expires <= now || expires - now > TimeDelta::days(30) {
        return Err(EXPIRY);
    }
    Ok(expires)
}
