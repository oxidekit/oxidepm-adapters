use std::collections::{BTreeSet, VecDeque};

use chrono::{DateTime, Utc};
use oxidepm_adapter_proto::text::is_sha256_hex;
use oxidepm_core::approval::{valid_id, Approval};
use serde::{Deserialize, Serialize};

use crate::decide::Recipient;
use crate::policy::valid_name;
use crate::state::ReadError;
use crate::{Error, State};

const FILE: &str = "uses.json";
const MAX_BYTES: usize = 1024 * 1024;
const AUDIT_LIMIT: usize = 1024;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Uses {
    pub batches: Vec<Batch>,
    // Keep consumption and its detailed audit note in the same atomic write.
    audit: VecDeque<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Batch {
    pub name: String,
    pub target: Recipient,
    pub digest: String,
    pub total: u32,
    pub used: u32,
    pub grants: Vec<Grant>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub id: String,
    pub expires: DateTime<Utc>,
    #[serde(default)]
    pub claiming: bool,
}

impl Uses {
    pub fn load(state: &State) -> Result<Self, Error> {
        let bytes = match state.read_private_bounded(FILE, MAX_BYTES) {
            Ok(bytes) => bytes,
            Err(ReadError::Missing) => return Ok(Self::default()),
            Err(_) => return Err(Error::UsesFile),
        };
        let uses: Self = serde_json::from_slice(&bytes).map_err(|_| Error::UsesFile)?;
        let mut ids = BTreeSet::new();
        if uses.audit.len() > AUDIT_LIMIT
            || uses.batches.iter().any(|batch| {
                !valid_name(&batch.name)
                    || !batch.target.valid()
                    || !is_sha256_hex(&batch.digest)
                    || !(1..=1_000).contains(&batch.total)
                    || batch.grants.is_empty()
                    || batch.used > batch.total
                    || batch.grants.len() > (batch.total - batch.used) as usize
                    || batch.grants.iter().filter(|grant| grant.claiming).count() > 1
                    || batch
                        .grants
                        .iter()
                        .any(|grant| !valid_id(&grant.id) || !ids.insert(&grant.id))
            })
        {
            return Err(Error::UsesFile);
        }
        Ok(uses)
    }

    pub fn save(&self, state: &State) -> Result<(), Error> {
        let bytes = serde_json::to_vec(self).map_err(|_| Error::UsesFile)?;
        if bytes.len() > MAX_BYTES {
            return Err(Error::UsesFile);
        }
        state.write_private(FILE, &bytes)
    }

    pub fn note(&mut self, note: String) {
        if self.audit.len() == AUDIT_LIMIT {
            self.audit.pop_front();
        }
        self.audit.push_back(note);
    }

    pub fn locate(&self, id: &str) -> Result<(usize, usize), Error> {
        self.batches
            .iter()
            .enumerate()
            .find_map(|(batch_index, batch)| {
                let grant = batch.grants.iter().position(|grant| grant.id == id)?;
                Some((batch_index, grant))
            })
            .ok_or(Error::UnknownGrant)
    }

    pub fn remove(&mut self, batch: usize, grant: usize) {
        self.batches[batch].grants.remove(grant);
        if self.batches[batch].grants.is_empty() {
            self.batches.remove(batch);
        }
    }

    pub fn prune_expired(&mut self) -> bool {
        let now = Utc::now();
        let mut changed = false;
        for batch in &mut self.batches {
            let before = batch.grants.len();
            batch
                .grants
                .retain(|grant| grant.claiming || grant.expires > now);
            changed |= before != batch.grants.len();
        }
        self.batches.retain(|batch| !batch.grants.is_empty());
        changed
    }
}

impl Batch {
    pub fn kind(&self) -> &'static str {
        self.target.kind()
    }

    pub fn subject(&self) -> String {
        match self.target {
            Recipient::Rotate { generation } => {
                format!("rotate {} (generation {generation})", self.name)
            }
            Recipient::App { .. } | Recipient::Run => {
                format!("{} for {}", self.name, self.target.label())
            }
        }
    }

    pub fn matches(&self, grant: &Grant, approval: &Approval) -> bool {
        approval.id == grant.id
            && approval.requester == "adapter:secrets"
            && approval.handler.is_none()
            && approval.kind == self.kind()
            && approval.subject == self.subject()
            && approval.subject_sha256.as_deref() == Some(&self.digest)
            && approval.expires_at == grant.expires
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn grant_expires_pins_auto_si_z_and_relaxed_parse() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        for ((secs, nanos), want) in [
            ((BASE, 0), "2026-12-10T12:34:56Z"),
            ((BASE, 120_000_000), "2026-12-10T12:34:56.120Z"),
            ((BASE, 123_400_000), "2026-12-10T12:34:56.123400Z"),
            ((BASE, 123_456_780), "2026-12-10T12:34:56.123456780Z"),
            ((BASE, 123_456_789), "2026-12-10T12:34:56.123456789Z"),
            ((0, 0), "1970-01-01T00:00:00Z"),
        ] {
            let grant = Grant {
                id: "apr_0123456789abcdef0123456789abcdef".into(),
                expires: at(secs, nanos),
                claiming: false,
            };
            let val = serde_json::to_value(&grant).unwrap();
            assert_eq!(val["expires"], want, "nanos={nanos}");
        }

        cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
            let raw = serde_json::json!({
                "id": "apr_0123456789abcdef0123456789abcdef",
                "expires": text,
                "claiming": false,
            });
            serde_json::from_value::<Grant>(raw)
                .ok()
                .map(|g| parts(g.expires))
        });
    }
}
