use std::path::{Path, PathBuf};

use oxidepm_adapter_kit::{scrub::digest_hex, state::StateDir};
use oxidepm_time::{SignedDuration, Timestamp};
use serde_json::{json, Value};

use crate::{
    receipt::{Receipt, RuleExpiries, Snapshot},
    rule::{self, Config, Rules},
    shape, Fault, CHANGED, MAX_STATE_BYTES, STATE,
};

pub(crate) struct Generated {
    grantee: String,
    text: String,
    installable: bool,
    pub digest: String,
    pub rule_expiries: RuleExpiries,
}

impl Generated {
    pub(crate) fn new(
        config: &Config,
        rules: &Rules,
        now: Timestamp,
        strict: bool,
    ) -> Result<Self, Fault> {
        let active: Vec<_> = rules.0.values().filter(|rule| rule.expires > now).collect();
        for rule in &active {
            if rule.expires - now > SignedDuration::from_hours(30 * 24) {
                return Err(STATE);
            }
            if rule.grantee != config.grantee
                || (rule.proposal.is_none()
                    && rule.approval_id.is_none()
                    && config.find(&rule.command.id) != Some(&rule.command))
            {
                return Err(CHANGED);
            }
        }
        let (text, installable) = match shape::render(&config.grantee, &active) {
            Ok(text) => (text, true),
            Err(_) if !strict => (rule::render(&active), false),
            Err(error) => return Err(error),
        };
        Ok(Self {
            grantee: config.grantee.clone(),
            digest: digest_hex(text.as_bytes()),
            text,
            installable,
            rule_expiries: active
                .iter()
                .map(|rule| (rule.command.id.clone(), rule.expires))
                .collect(),
        })
    }

    fn name(&self) -> String {
        format!("50-oxidepm-{}", self.grantee)
    }

    pub(crate) fn subject(&self) -> String {
        format!("{} rules for {}", self.rule_expiries.len(), self.grantee)
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        Snapshot {
            digest: self.digest.clone(),
            rule_expiries: self.rule_expiries.clone(),
        }
    }

    pub(crate) fn save(&self, state: &StateDir, state_path: &Path) -> Result<PathBuf, Fault> {
        let receipt = self.installable.then(|| Receipt::load(state)).transpose()?;
        let name = self.name();
        let path = Path::new("generated").join(&name);
        let dir = StateDir::open(state_path.join("generated")).map_err(|_| STATE)?;
        dir.write_private(&name, self.text.as_bytes())
            .map_err(|_| STATE)?;
        if let Some(mut receipt) = receipt {
            receipt.generated = Some(self.snapshot());
            receipt.save(state)?;
        }
        Ok(path)
    }

    pub(crate) fn metadata(&self, path: &Path) -> Value {
        json!({
            "path": path,
            "sha256": self.digest,
            "rules": self.rule_expiries.len(),
            "validation": "unvalidated"
        })
    }

    pub(crate) fn verify_saved(&self, state_path: &Path) -> Result<(), Fault> {
        let dir = StateDir::open(state_path.join("generated")).map_err(|_| STATE)?;
        let bytes = dir
            .read_private(&self.name(), MAX_STATE_BYTES)
            .map_err(|_| STATE)?;
        shape::validate(&bytes)?;
        if bytes != self.text.as_bytes() {
            return Err(crate::request::CHANGED_RULES);
        }
        Ok(())
    }

    pub(crate) fn save_checked(&self, state_path: &Path) -> Result<PathBuf, Fault> {
        // A later generation must not replace the bytes named by earlier instructions.
        let path = state_path.join("checked");
        let dir = StateDir::open(&path).map_err(|_| STATE)?;
        dir.write_private(&self.digest, self.text.as_bytes())
            .map_err(|_| STATE)?;
        Ok(path.join(&self.digest))
    }

    pub(crate) fn instructions(&self, path: &Path) -> Result<String, Fault> {
        let path = path
            .to_str()
            .filter(|path| oxidepm_adapter_kit::scrub::clean_line(path, path.len()) == *path)
            .ok_or(STATE)?;
        let file = format!("'{}'", path.replace('\'', "'\\''"));
        let installed = format!("/etc/sudoers.d/{}", self.name());
        let digest = &self.digest;
        let expiry = self.rule_expiries.values().min().map_or_else(
            || "None (the file has no active rules).".into(),
            |ts| ts.rfc3339_plus00(),
        );
        Ok(format!(
            "sudo visudo -cf {file} &&\n\
             test \"$(sha256sum < {file})\" = '{digest}  -' &&\n\
             sudo install -o root -g root -m 0440 {file} {installed} &&\n\
             sudo visudo -c &&\n\
             sudo sha256sum {installed}\n\n\
             After installation, paste the digest into: oxidepm privilege-rules attest HEX\n\
             Soonest expiry: {expiry}\n\
             Expiry requires you to replace the installed file.\n\
             The adapter checks the file shape. Your visudo command checks sudoers syntax.\n\
             {}",
            crate::PASSWORD_WARNING,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::rule::{Entry, Rule};

    fn at(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_unix(secs, nanos).unwrap()
    }

    #[test]
    fn instructions_and_rendered_rules_pin_plus00_format() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        let now = at(BASE - 3600, 0);
        for (nanos, want) in [
            (0, "2026-12-10T12:34:56+00:00"),
            (120_000_000, "2026-12-10T12:34:56.120+00:00"),
            (123_400_000, "2026-12-10T12:34:56.123400+00:00"),
            (123_456_780, "2026-12-10T12:34:56.123456780+00:00"),
            (123_456_789, "2026-12-10T12:34:56.123456789+00:00"),
        ] {
            let entry = Entry {
                id: "REPORT".into(),
                program: "/opt/fixture/report".into(),
                args: vec!["status".into()],
                run_as: "root".into(),
            };
            let config: Config = serde_json::from_value(json!({
                "grantee": "operator",
                "commands": [{
                    "id": "REPORT",
                    "program": "/opt/fixture/report",
                    "args": ["status"],
                    "run_as": "root"
                }]
            }))
            .unwrap();
            let rule = Rule {
                grantee: "operator".into(),
                command: entry,
                tag: "ops".into(),
                reason: "status".into(),
                expires: at(BASE, nanos),
                proposal: None,
                approval_id: None,
            };
            let rendered = shape::render("operator", &[&rule]).unwrap();
            assert!(
                rendered.contains(&format!("# Rule REPORT expires {want}\n")),
                "nanos={nanos} rendered={rendered}"
            );
            let mut map = BTreeMap::new();
            map.insert("REPORT".into(), rule);
            let gen = Generated::new(&config, &Rules(map), now, true).unwrap();
            let instructions = gen.instructions(Path::new("/srv/checked/abc")).unwrap();
            assert!(
                instructions.contains(&format!("Soonest expiry: {want}\n")),
                "nanos={nanos} instructions={instructions}"
            );
        }
    }
}
