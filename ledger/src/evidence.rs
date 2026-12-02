use std::io;

use serde::{Deserialize, Serialize};

use crate::decisions::{no_decision, number_arg, Decisions};
use crate::journal::hash;
use crate::{Row, RowState, Store};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Evidence {
    Legacy(String),
    Link(EvidenceLink),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Commit,
    Gate,
    Decision,
    Manifest,
}

impl EvidenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Gate => "gate",
            Self::Decision => "decision",
            Self::Manifest => "manifest",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Verification {
    #[serde(rename = "verified")]
    Verified,
    #[serde(rename = "unverified: outside the grant")]
    OutsideGrant,
}

impl Verification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::OutsideGrant => "unverified: outside the grant",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceLink {
    pub kind: EvidenceKind,
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(default, alias = "sha256", skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Verification>,
}

impl EvidenceLink {
    pub(crate) fn validate(&self) -> io::Result<()> {
        if self.reference.trim().is_empty()
            || self.reference.len() > 256
            || self.reference.chars().any(char::is_control)
        {
            return Err(input_error(
                "evidence ref must be 1 to 256 bytes with no control characters",
            ));
        }
        if let Some(checksum) = &self.checksum {
            if checksum.len() != 64 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(input_error(
                    "evidence checksum must be 64 SHA-256 hex digits",
                ));
            }
        } else if self.kind != EvidenceKind::Decision {
            return Err(self.checksum_required());
        }
        Ok(())
    }

    fn checksum_required(&self) -> io::Error {
        input_error(format!(
            "{} evidence is outside the grant and requires a SHA-256 checksum",
            self.kind.as_str()
        ))
    }

    fn verify(&mut self, decisions: Option<&Decisions>) -> io::Result<()> {
        self.validate()?;
        if let Some(checksum) = &mut self.checksum {
            checksum.make_ascii_lowercase();
        }
        let verification =
            if let Some(decisions) = decisions.filter(|_| self.kind == EvidenceKind::Decision) {
                let n = number_arg(&self.reference)?;
                let decision = decisions.original(n).ok_or_else(|| no_decision(n))?;
                if let Some(checksum) = &self.checksum {
                    if *checksum != hash(&serde_json::to_vec(decision)?) {
                        return Err(input_error(format!("checksum mismatch for decision {n}")));
                    }
                }
                self.reference = n.to_string();
                Verification::Verified
            } else {
                if self.checksum.is_none() {
                    return Err(self.checksum_required());
                }
                Verification::OutsideGrant
            };
        self.verification = Some(verification);
        Ok(())
    }
}

impl Store {
    pub(crate) fn verify_evidence<'a>(
        &self,
        links: impl IntoIterator<Item = &'a mut EvidenceLink>,
    ) -> io::Result<()> {
        let mut decisions = None;
        for link in links {
            if link.kind == EvidenceKind::Decision && decisions.is_none() {
                decisions = Some(self.replay_decisions(false)?);
            }
            link.verify(decisions.as_ref())?;
        }
        Ok(())
    }
}

pub(crate) fn validate_move(
    before: Option<&Row>,
    after: Option<&Row>,
    undo: bool,
    undo_evidence: Option<&EvidenceLink>,
) -> io::Result<()> {
    let progress =
        |row: Option<&Row>| row.map_or((0, false), |row| (row.steps, row.state == RowState::Done));
    if progress(before) == progress(after) {
        return Ok(());
    }
    if undo {
        if undo_evidence.is_none() {
            return Err(input_error(
                "undoing progress requires --evidence LINK_JSON",
            ));
        }
    } else if !after.is_some_and(|row| {
        row.evidence.iter().any(|evidence| {
            matches!(evidence, Evidence::Link(_))
                && !before.is_some_and(|previous| previous.evidence.contains(evidence))
        })
    }) {
        return Err(input_error(
            "a progress change requires a new evidence link",
        ));
    }
    Ok(())
}

fn input_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
