use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use oxidepm_time::Timestamp;
use oxidepm_adapter_kit::scrub::{clean_line, digest_hex};
use oxidepm_adapter_kit::state::StateDir;
use oxidepm_core::approval::valid_id;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    deny, is_missing, Fault, CONFIG, CONFIG_ERROR, MAX_RULES, MAX_STATE_BYTES, STATE, STORE,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub id: String,
    pub program: String,
    pub args: Vec<String>,
    pub run_as: String,
}

pub(crate) fn valid_identity(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || *byte == b'_')
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

fn valid_token(token: &str, max: usize, extra: &[u8]) -> bool {
    !token.is_empty()
        && token.len() <= max
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(&byte))
}

pub(crate) fn valid_program(program: &str) -> bool {
    valid_token(program, 1024, b"/._-")
        && program
            .strip_prefix('/')
            .is_some_and(|path| path.split('/').all(|part| !matches!(part, "" | "." | "..")))
}

pub(crate) fn valid_args<'a>(args: impl Iterator<Item = &'a str>) -> bool {
    args.enumerate()
        .all(|(index, arg)| index < 16 && valid_token(arg, 200, b"._/@+-"))
}

pub(crate) fn valid_note(text: &str, max: usize) -> bool {
    !text.trim().is_empty()
        && text.len() <= max
        && text
            .bytes()
            .all(|byte| byte == b' ' || byte.is_ascii_graphic())
}

impl Entry {
    pub(crate) fn same_action(&self, other: &Self) -> bool {
        self.program == other.program && self.args == other.args && self.run_as == other.run_as
    }

    pub(crate) fn validate(&self) -> Result<(), Fault> {
        if self.id.is_empty()
            || self.id.len() > 32
            || !self
                .id
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
            || !valid_identity(&self.run_as)
            || !valid_program(&self.program)
            || !valid_args(self.args.iter().map(String::as_str))
        {
            return Err(CONFIG_ERROR);
        }

        if let Some(family) = deny::family(&self.program) {
            let message = match family {
                "editor" => "The draft policy refuses editors.",
                "pager" => "The draft policy refuses pagers.",
                "interpreter" => "The draft policy refuses interpreters.",
                "package manager" => "The draft policy refuses package managers.",
                "command runner" => "The draft policy refuses command runners.",
                "archive or transfer tool" => {
                    "The draft policy refuses archive and transfer tools."
                }
                "tracing or debugging tool" => {
                    "The draft policy refuses tracing and debugging tools."
                }
                "system administration tool" => {
                    "The draft policy refuses system administration tools."
                }
                "filesystem modification tool" => {
                    "The draft policy refuses filesystem modification tools."
                }
                _ => "The draft policy refuses this command.",
            };
            return Err(("denied_program", message));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub grantee: String,
    commands: Vec<Entry>,
}

impl Config {
    pub(crate) fn load(state: &StateDir) -> Result<Self, Fault> {
        let bytes = state
            .read_private(CONFIG, MAX_STATE_BYTES)
            .map_err(|_| CONFIG_ERROR)?;
        let config: Self = serde_json::from_slice(&bytes).map_err(|_| CONFIG_ERROR)?;
        if !valid_identity(&config.grantee) || config.commands.len() > MAX_RULES {
            return Err(CONFIG_ERROR);
        }
        let mut ids = BTreeSet::new();
        let mut actions = BTreeSet::new();
        for command in &config.commands {
            command.validate()?;
            if !ids.insert(&command.id)
                || !actions.insert((&command.program, &command.args, &command.run_as))
            {
                return Err(CONFIG_ERROR);
            }
        }
        Ok(config)
    }

    pub(crate) fn find(&self, id: &str) -> Option<&Entry> {
        self.commands.iter().find(|entry| entry.id == id)
    }
}

pub(crate) fn approval_rule_id(approval_id: &str) -> Option<String> {
    valid_id(approval_id).then(|| {
        format!(
            "APPROVAL_{}",
            digest_hex(approval_id.as_bytes())[..23].to_ascii_uppercase()
        )
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rule {
    pub grantee: String,
    pub command: Entry,
    pub tag: String,
    pub reason: String,
    pub expires: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
}

impl Rule {
    pub(crate) fn metadata(&self, now: Timestamp) -> Value {
        json!({
            "id": self.command.id,
            "tag": clean_line(&self.tag, 64),
            "expires": self.expires,
            "expired": self.expires <= now,
            "validation": "unvalidated"
        })
    }

    fn validate(&self) -> Result<(), Fault> {
        self.command.validate()?;
        if !valid_identity(&self.grantee)
            || !valid_note(&self.tag, 64)
            || !valid_note(&self.reason, 200)
            || (self.proposal.is_some() && self.approval_id.is_some())
            || self.proposal.as_deref().is_some_and(|name| {
                crate::proposal::id(name).as_deref() != Some(self.command.id.as_str())
            })
            || self
                .approval_id
                .as_deref()
                .is_some_and(|id| approval_rule_id(id).as_deref() != Some(self.command.id.as_str()))
        {
            return Err(STATE);
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Rules(pub BTreeMap<String, Rule>);

impl Rules {
    pub(crate) fn load(state: &StateDir) -> Result<Self, Fault> {
        let bytes = match state.read_private(STORE, MAX_STATE_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if is_missing(&error) => return Ok(Self::default()),
            Err(_) => return Err(STATE),
        };
        let list: Vec<Rule> = serde_json::from_slice(&bytes).map_err(|_| STATE)?;
        if list.len() > MAX_RULES {
            return Err(STATE);
        }
        let mut rules = BTreeMap::new();
        for rule in list {
            rule.validate()?;
            if rules.insert(rule.command.id.clone(), rule).is_some() {
                return Err(STATE);
            }
        }
        Ok(Self(rules))
    }

    pub(crate) fn save(&self, state: &StateDir) -> Result<(), Fault> {
        let bytes = serde_json::to_vec(&self.0.values().collect::<Vec<_>>()).map_err(|_| STATE)?;
        if bytes.len() > MAX_STATE_BYTES {
            return Err(STATE);
        }
        state.write_private(STORE, &bytes).map_err(|_| STATE)
    }
}

pub(crate) fn render(rules: &[&Rule]) -> String {
    let mut draft = format!(
        "# OxidePM privilege rule draft (unvalidated)\n# Active rules: {}\n",
        rules.len()
    );
    for rule in rules {
        let entry = &rule.command;
        let args = if entry.args.is_empty() {
            "\"\"".into()
        } else {
            entry.args.join(" ")
        };
        writeln!(
            draft,
            "Cmnd_Alias OXPM_{} = {} {args}",
            entry.id, entry.program
        )
        .expect("write to string");
        writeln!(
            draft,
            "{} ALL=({}) NOEXEC: OXPM_{}",
            rule.grantee, entry.run_as, entry.id
        )
        .expect("write to string");
    }
    draft
}

#[cfg(test)]
mod tests {
    use oxidepm_time::SignedDuration;

    use super::*;

    const SAMPLE_ID: &str = "apr_0123456789abcdef0123456789abcdef";

    fn sample_rule(id: String, proposal: Option<String>, approval_id: Option<String>) -> Rule {
        Rule {
            grantee: "operator".into(),
            command: Entry {
                id,
                program: "/opt/fixture/report".into(),
                args: vec!["status".into()],
                run_as: "root".into(),
            },
            tag: "ops".into(),
            reason: "Read report status".into(),
            expires: Timestamp::now() + SignedDuration::from_hours(24),
            proposal,
            approval_id,
        }
    }

    #[test]
    fn approval_rule_id_is_deterministic_and_valid() {
        let id = approval_rule_id(SAMPLE_ID).unwrap();
        assert_eq!(id, approval_rule_id(SAMPLE_ID).unwrap());
        assert_eq!(id.len(), 32);
        assert!(id.starts_with("APPROVAL_"));
        assert!(id
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'));
        assert!(approval_rule_id("not-an-id").is_none());
    }

    #[test]
    fn rule_validate_enforces_approval_provenance() {
        let valid_id = approval_rule_id(SAMPLE_ID).unwrap();
        assert!(sample_rule(valid_id.clone(), None, Some(SAMPLE_ID.into()))
            .validate()
            .is_ok());

        assert_eq!(
            sample_rule("WRONG_ID".into(), None, Some(SAMPLE_ID.into())).validate(),
            Err(STATE)
        );
        assert_eq!(
            sample_rule(
                valid_id,
                Some("daily-report".into()),
                Some(SAMPLE_ID.into())
            )
            .validate(),
            Err(STATE)
        );

        let legacy: Rule = serde_json::from_value(json!({
            "grantee": "operator",
            "command": {
                "id": "REPORT",
                "program": "/opt/fixture/report",
                "args": ["status"],
                "run_as": "root"
            },
            "tag": "daily",
            "reason": "Legacy rule",
            "expires": "2030-01-02T00:00:00Z"
        }))
        .unwrap();
        assert!(legacy.approval_id.is_none());
        assert!(legacy.validate().is_ok());
    }
}
