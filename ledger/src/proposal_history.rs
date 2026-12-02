//! Approval history accompanies the existing, independently verifiable row journal.

use std::io::{self, Read};
use std::path::Path;

use oxidepm_adapter_proto::text::is_sha256_hex;
use oxidepm_core::approval::{valid_id, Approval};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

use crate::approval::actor_label;
use crate::files::{invalid, private_dir, PrivateDir};
use crate::journal::{hash, Record};
use crate::{Operation, Record as RowRecord};

const DIR: &str = "applied-proposals";
const MAX_RECORD_BYTES: usize = 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum OperationName {
    ProposalApplied,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppliedProposal {
    operation: OperationName,
    pub journal_sha256: String,
    pub approval_id: String,
    pub requester: String,
    pub decider: String,
    pub subject_sha256: String,
}

pub type ProposalRecord = Record<AppliedProposal>;

impl AppliedProposal {
    pub(crate) fn record(approval: &Approval, row: &RowRecord) -> io::Result<ProposalRecord> {
        let entry = Self {
            operation: OperationName::ProposalApplied,
            journal_sha256: hash(&row.line()?),
            approval_id: approval.id.clone(),
            requester: approval.requester.clone(),
            decider: approval.decider.clone().unwrap_or_default(),
            subject_sha256: approval.subject_sha256.clone().unwrap_or_default(),
        };
        entry.validate(&entry.journal_sha256, row)?;
        Record::new(entry)
    }

    pub(crate) fn matches(&self, approval: &Approval) -> bool {
        self.approval_id == approval.id
            && self.requester == approval.requester
            && Some(self.decider.as_str()) == approval.decider.as_deref()
            && Some(self.subject_sha256.as_str()) == approval.subject_sha256.as_deref()
    }

    fn validate(&self, sha256: &str, row: &RowRecord) -> io::Result<()> {
        if self.journal_sha256 != sha256
            || row.entry.operation != Operation::Set
            || row.entry.after.as_ref().map(|row| row.updated_by.as_str())
                != Some(self.requester.as_str())
            || !valid_id(&self.approval_id)
            || !actor_label(&self.requester, "ai:")
            || !actor_label(&self.decider, "human:")
            || !is_sha256_hex(&self.subject_sha256)
        {
            return Err(invalid("invalid applied proposal history record"));
        }
        Ok(())
    }
}

pub(crate) struct ProposalHistory(Option<PrivateDir>);

impl ProposalHistory {
    pub(crate) fn open(ledger_dir: &Path) -> io::Result<Self> {
        if !private_dir(&ledger_dir.join(DIR), false)? {
            return Ok(Self(None));
        }
        Ok(Self(PrivateDir::open(ledger_dir)?.child(DIR, false)?))
    }

    pub(crate) fn get(&self, sha256: &str, row: &RowRecord) -> io::Result<Option<ProposalRecord>> {
        let Some(dir) = &self.0 else { return Ok(None) };
        let Some(file) = dir.file(sha256, OFlags::RDONLY)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take((MAX_RECORD_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(invalid("proposal history record is too large"));
        }
        let record = ProposalRecord::decode(&bytes)?;
        record.entry.validate(sha256, row)?;
        Ok(Some(record))
    }

    pub(crate) fn stage(ledger_dir: &Path, record: &ProposalRecord) -> io::Result<()> {
        let dir = PrivateDir::open(ledger_dir)?
            .child(DIR, true)?
            .ok_or_else(|| invalid("proposal history directory is missing"))?;
        // The row record makes this history visible. Stage it durably first so
        // a complete row record always has its approval ID after interruption.
        dir.write_atomic(&record.entry.journal_sha256, &record.line()?)
    }
}
