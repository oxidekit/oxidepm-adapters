//! An approval binds the exact proposal text and the row it names.

use std::io;

use oxidepm_core::approval::{payload_digest, sanitize_text, Approval};
use serde::{Deserialize, Deserializer, Serialize};

use crate::evidence::{EvidenceKind, EvidenceLink, Verification};
use crate::{check_id, Row, RowState};

const MAX_PAYLOAD_CHARS: usize = 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    pub ledger: String,
    pub row: String,
    #[serde(rename = "move")]
    pub movement: Move,
    evidence: Vec<ProposalEvidence>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Move {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub state: Option<RowState>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub step: Option<u8>,
}

// Proposal inputs use the canonical evidence keys. Verification is always determined anew.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProposalEvidence {
    kind: EvidenceKind,
    #[serde(rename = "ref")]
    reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checksum: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verification: Option<Verification>,
}

impl Proposal {
    pub fn parse(payload: &str) -> io::Result<Self> {
        check_size(payload)?;
        let proposal: Self = serde_json::from_str(payload).map_err(|error| {
            input(format!(
                "invalid proposal payload: {}",
                sanitize_text(&error.to_string())
            ))
        })?;
        proposal.validate()?;
        Ok(proposal)
    }

    pub fn validate(&self) -> io::Result<()> {
        check_id(&self.ledger)?;
        check_id(&self.row)?;
        if self.movement.state.is_none() && self.movement.step.is_none() {
            return Err(input("a proposal move requires state or step"));
        }
        if self.movement.step.is_some_and(|step| step > 10) {
            return Err(input("proposal step must be 0 to 10"));
        }
        for evidence in &self.evidence {
            evidence.link().validate()?;
            if sanitize_text(&evidence.reference) != evidence.reference {
                return Err(input("proposal evidence ref contains display controls"));
            }
        }
        check_size(&serde_json::to_string(self)?)
    }

    pub(crate) fn bound(approval: &Approval) -> io::Result<Self> {
        let payload = approval
            .payload
            .as_deref()
            .ok_or_else(|| input("the approval has no proposal payload"))?;
        let proposal = Self::parse(payload)?;
        if approval.subject_sha256.as_deref() != Some(&payload_digest(payload)) {
            return Err(input("proposal payload does not match its SHA-256 digest"));
        }
        if approval.subject != format!("{}/{}", proposal.ledger, proposal.row) {
            return Err(input(
                "proposal ledger and row do not match the approval subject",
            ));
        }
        Ok(proposal)
    }

    pub(crate) fn links(&self) -> Vec<EvidenceLink> {
        self.evidence.iter().map(ProposalEvidence::link).collect()
    }
}

fn check_size(payload: &str) -> io::Result<()> {
    if payload.chars().nth(MAX_PAYLOAD_CHARS).is_some() {
        return Err(input("proposal payload exceeds 1024 characters"));
    }
    Ok(())
}

impl Move {
    pub(crate) fn apply(&self, row: &mut Row) {
        row.state = self.state.unwrap_or(row.state);
        row.steps = self.step.unwrap_or(row.steps);
    }
}

impl ProposalEvidence {
    fn link(&self) -> EvidenceLink {
        EvidenceLink {
            kind: self.kind,
            reference: self.reference.clone(),
            checksum: self.checksum.clone(),
            verification: None,
        }
    }
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

pub(crate) fn input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Proposal;

    #[test]
    fn a_move_with_maximum_length_ids_and_evidence_fits_in_one_payload() {
        let payload = json!({
            "ledger": "l".repeat(64),
            "row": "r".repeat(64),
            "move": {"state": "done", "step": 10},
            "evidence": [{
                "kind": "manifest",
                "ref": "a".repeat(256),
                "checksum": "b".repeat(64),
            }]
        });
        let mut raw = payload.to_string();
        assert!(raw.chars().count() < 1024);
        raw.push_str(&" ".repeat(1024 - raw.chars().count()));
        assert!(Proposal::parse(&raw).is_ok());
        raw.push(' ');
        assert!(Proposal::parse(&raw)
            .unwrap_err()
            .to_string()
            .contains("exceeds 1024 characters"));
    }

    #[test]
    fn the_move_and_evidence_have_only_their_declared_fields() {
        for invalid in [
            r#"{"ledger":"release","row":"build","move":{},"evidence":[]}"#,
            r#"{"ledger":"release","row":"build","move":{"step":11},"evidence":[]}"#,
            r#"{"ledger":"release","row":"build","move":{"step":null},"evidence":[]}"#,
            r#"{"ledger":"release","row":"build","move":{"step":1,"step":2},"evidence":[]}"#,
            r#"{"ledger":"release","row":"build","move":{"state":"done"},"evidence":[],"extra":1}"#,
            r#"{"ledger":"release","row":"build","move":{"step":2},"evidence":[{"kind":"gate","ref":"gate.json"}]}"#,
            r#"{"ledger":"release","row":"build","move":{"step":2},"evidence":[{"kind":"decision","ref":"2","extra":1}]}"#,
        ] {
            assert!(Proposal::parse(invalid).is_err(), "{invalid}");
        }
    }
}
