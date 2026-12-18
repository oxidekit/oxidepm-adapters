use std::{collections::BTreeMap, path::Path};

use chrono::{DateTime, Utc};
use oxidepm_adapter_kit::{
    scrub::{clean_line, digest_hex},
    state::StateDir,
};
use oxidepm_adapter_proto::text::is_sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{is_missing, shape, Fault, MAX_STATE_BYTES, STATE};

const FILE: &str = "receipt.json";

pub(crate) type RuleExpiries = BTreeMap<String, DateTime<Utc>>;

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Receipt {
    pub generated: Option<Snapshot>,
    pub checked: Option<Checked>,
    pub attestation: Option<Attestation>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Snapshot {
    pub digest: String,
    pub rule_expiries: RuleExpiries,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Checked {
    #[serde(flatten)]
    pub snapshot: Snapshot,
    pub at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Attestation {
    pub digest: String,
    pub compared_to: String,
    pub at: DateTime<Utc>,
    pub note: String,
    pub rule_expiries: RuleExpiries,
}

impl Receipt {
    pub(crate) fn load(state: &StateDir) -> Result<Self, Fault> {
        match state.read_private(FILE, MAX_STATE_BYTES) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| STATE),
            Err(error) if is_missing(&error) => Ok(Self::default()),
            Err(_) => Err(STATE),
        }
    }

    pub(crate) fn save(&self, state: &StateDir) -> Result<(), Fault> {
        let bytes = serde_json::to_vec(self).map_err(|_| STATE)?;
        state.write_private(FILE, &bytes).map_err(|_| STATE)
    }

    pub(crate) fn latest_generated(&self) -> Option<&Snapshot> {
        self.generated
            .as_ref()
            .or_else(|| self.checked.as_ref().map(|checked| &checked.snapshot))
    }

    fn expiries(&self, state_path: &Path, digest: &str) -> RuleExpiries {
        for snapshot in self
            .generated
            .iter()
            .chain(self.checked.iter().map(|checked| &checked.snapshot))
        {
            if snapshot.digest == digest {
                return snapshot.rule_expiries.clone();
            }
        }
        if let Some(prior) = self
            .attestation
            .as_ref()
            .filter(|prior| prior.digest == digest)
        {
            return prior.rule_expiries.clone();
        }
        checked_expiries(state_path, digest).unwrap_or_default()
    }
}

pub(crate) fn attest(
    state: &StateDir,
    state_path: &Path,
    digest: &str,
    note: &str,
    now: DateTime<Utc>,
) -> Result<Value, Fault> {
    if !is_sha256_hex(digest) {
        return Err((
            "invalid_digest",
            "Use a SHA-256 digest of 64 lowercase hexadecimal characters.",
        ));
    }
    let mut receipt = Receipt::load(state)?;
    let compared_to = receipt
        .latest_generated()
        .ok_or((
            "no_generated_file",
            "Generate a rule file before submitting an attestation.",
        ))?
        .digest
        .clone();
    let attestation = Attestation {
        digest: digest.into(),
        compared_to,
        at: now,
        note: clean_line(note, 80),
        rule_expiries: receipt.expiries(state_path, digest),
    };
    let reply = json!({
        "digest": attestation.digest,
        "compared_to": attestation.compared_to,
        "matches": attestation.digest == attestation.compared_to,
        "at": attestation.at,
        "note": attestation.note,
    });
    receipt.attestation = Some(attestation);
    receipt.save(state)?;
    Ok(reply)
}

fn checked_expiries(state_path: &Path, digest: &str) -> Option<RuleExpiries> {
    let path = state_path.join("checked");
    path.symlink_metadata().ok()?;
    let dir = StateDir::open(path).ok()?;
    let bytes = dir.read_private(digest, MAX_STATE_BYTES).ok()?;
    if digest_hex(&bytes) != digest {
        return None;
    }
    shape::validate(&bytes).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    text.lines()
        .filter_map(|line| line.strip_prefix("# Rule "))
        .map(|line| {
            let (id, expires) = line.split_once(" expires ")?;
            Some((id.to_owned(), expires.parse().ok()?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::{Entry, Rule};

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn at(secs: i64, nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, nanos).unwrap()
    }

    fn parts(time: DateTime<Utc>) -> (i64, u32) {
        (time.timestamp(), time.timestamp_subsec_nanos())
    }

    #[test]
    fn receipt_and_rule_serde_pin_auto_si_z_and_relaxed_parse() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        for (nanos, want) in [
            (0, "2026-12-10T12:34:56Z"),
            (120_000_000, "2026-12-10T12:34:56.120Z"),
            (123_400_000, "2026-12-10T12:34:56.123400Z"),
            (123_456_780, "2026-12-10T12:34:56.123456780Z"),
            (123_456_789, "2026-12-10T12:34:56.123456789Z"),
        ] {
            let ts = at(BASE, nanos);
            let mut expiries = BTreeMap::new();
            expiries.insert("REPORT".into(), ts);
            let receipt = Receipt {
                generated: Some(Snapshot {
                    digest: "a".repeat(64),
                    rule_expiries: expiries.clone(),
                }),
                checked: Some(Checked {
                    snapshot: Snapshot {
                        digest: "a".repeat(64),
                        rule_expiries: expiries.clone(),
                    },
                    at: ts,
                }),
                attestation: Some(Attestation {
                    digest: "a".repeat(64),
                    compared_to: "a".repeat(64),
                    at: ts,
                    note: "ok".into(),
                    rule_expiries: expiries,
                }),
            };
            let val = serde_json::to_value(&receipt).unwrap();
            assert_eq!(val["generated"]["rule_expiries"]["REPORT"], want);
            assert_eq!(val["checked"]["at"], want);
            assert_eq!(val["attestation"]["at"], want);

            let rule = Rule {
                grantee: "operator".into(),
                command: Entry {
                    id: "REPORT".into(),
                    program: "/opt/fixture/report".into(),
                    args: vec!["status".into()],
                    run_as: "root".into(),
                },
                tag: "ops".into(),
                reason: "status".into(),
                expires: ts,
                proposal: None,
                approval_id: None,
            };
            assert_eq!(serde_json::to_value(&rule).unwrap()["expires"], want);
            assert_eq!(rule.metadata(ts)["expires"], want);
        }

        cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
            let rec: Checked = serde_json::from_value(json!({
                "digest": "a".repeat(64),
                "rule_expiries": { "REPORT": text },
                "at": text,
            }))
            .ok()?;
            assert_eq!(parts(rec.at), parts(rec.snapshot.rule_expiries["REPORT"]));
            Some(parts(rec.at))
        });
    }
}
