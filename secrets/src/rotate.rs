use std::collections::BTreeMap;

use hmac::{Hmac, Mac};
use oxidepm_adapter_sdk::Output;
use oxidepm_core::approval::ApprovalState;
use oxidepm_time::Timestamp;
use rustix::rand::{getrandom, GetRandomFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::consume::is_immediate_refusal;
use crate::decide::{audit_name, rotation_binding_digest, Recipient, ROTATE_KIND};
use crate::envfile;
use crate::policy::valid_name;
use crate::state::ReadError;
use crate::uses::{Batch, Grant, Uses};
use crate::{Error, Flow, Policy, State};

type HmacSha256 = Hmac<Sha256>;

const FILE: &str = "rotations.json";
const MAX_BYTES: usize = 256 * 1024;
const MAX_ENTRIES: usize = 1024;
const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const ROTATE_PURPOSE: &str = "Rotate secret value in local envfile";
const CHECKLIST_NOTES: [&str; 3] = [
    "The old value stops working here.",
    "Nothing is changed in the places listed.",
    "No host or account is contacted.",
];

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rotations {
    pub secrets: BTreeMap<String, RotationRecord>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RotationRecord {
    pub generation: u64,
    pub rotated_at: Timestamp,
    pub salt: String,
    pub marker: String,
    pub previous_marker: String,
}

impl Rotations {
    pub fn load(state: &State) -> Result<Self, Error> {
        let bytes = match state.read_private_bounded(FILE, MAX_BYTES) {
            Ok(bytes) => bytes,
            Err(ReadError::Missing) => return Ok(Self::default()),
            Err(_) => return Err(Error::RotationsFile),
        };
        let rotations: Self = serde_json::from_slice(&bytes).map_err(|_| Error::RotationsFile)?;
        if rotations.secrets.len() > MAX_ENTRIES
            || rotations.secrets.iter().any(|(name, record)| {
                !valid_name(name)
                    || record.generation == 0
                    || !is_lower_hex(&record.salt, 64)
                    || !is_lower_hex(&record.marker, 16)
                    || !is_lower_hex(&record.previous_marker, 16)
            })
        {
            return Err(Error::RotationsFile);
        }
        Ok(rotations)
    }

    pub fn save(&self, state: &State) -> Result<(), Error> {
        if self.secrets.len() > MAX_ENTRIES {
            return Err(Error::RotationsFile);
        }
        let bytes = serde_json::to_vec(self).map_err(|_| Error::RotationsFile)?;
        if bytes.len() > MAX_BYTES {
            return Err(Error::RotationsFile);
        }
        state
            .write_private(FILE, &bytes)
            .map_err(|_| Error::RotationsFile)
    }

    pub fn generation(&self, name: &str) -> u64 {
        self.secrets.get(name).map_or(0, |record| record.generation)
    }

    /// Public status view: generation and timestamp only, never markers or salts.
    pub fn status_for(&self, policy: &Policy<'_>) -> Vec<Value> {
        policy
            .names()
            .map(|name| match self.secrets.get(name) {
                Some(record) => json!({
                    "name": name,
                    "generation": record.generation,
                    "rotated_at": record.rotated_at,
                }),
                None => json!({
                    "name": name,
                    "generation": 0,
                    "rotated_at": Value::Null,
                }),
            })
            .collect()
    }
}

impl Flow<'_> {
    pub async fn rotate(
        &self,
        uses: &mut Uses,
        name: &str,
        args: &[&str],
        dry_run: bool,
        out: &Output,
    ) -> Result<Value, Error> {
        let result = self.create_rotation(uses, name, args, dry_run, out).await;
        if !dry_run {
            match &result {
                Ok(_) => {}
                Err(Error::UsesFile | Error::RotationsFile) => {
                    self.notify(&format!("rotate denied: {}", audit_name(name)))
                        .await;
                }
                Err(_) => {
                    self.record(uses, format!("rotate denied: {}", audit_name(name)))
                        .await?;
                }
            }
        }
        result
    }

    async fn create_rotation(
        &self,
        uses: &mut Uses,
        name: &str,
        args: &[&str],
        dry_run: bool,
        out: &Output,
    ) -> Result<Value, Error> {
        let requested_ttl = parse_rotate_options(args)?;
        if !valid_name(name) {
            return Err(Error::Denied("The reference name is invalid."));
        }
        let policy = Policy::load(self.state)?;
        let entry = policy
            .entry(name)
            .ok_or(Error::Denied("The name is absent from policy."))?;
        if entry.rotate_length().is_none() {
            return Err(Error::InvalidPolicy);
        }
        envfile::inspect_for_rotate(self.state, entry).map_err(Error::Backend)?;
        let rotations = Rotations::load(self.state)?;
        let generation = rotations.generation(name);

        let mut checklist = entry.cleaned_dependants();
        checklist.extend(CHECKLIST_NOTES.iter().map(|line| (*line).to_owned()));
        for line in &checklist {
            out.stdout(format!("{line}\n"));
        }

        if dry_run {
            return Ok(json!({
                "name": name,
                "generation": generation,
                "dry_run": true,
                "checklist": checklist,
            }));
        }

        let digest = rotation_binding_digest(&policy, name, generation).ok_or(Error::Binding)?;
        let ttl = requested_ttl.unwrap_or(entry.ttl_secs).min(entry.ttl_secs);
        let mut batch = Batch {
            name: name.into(),
            target: Recipient::Rotate { generation },
            digest,
            total: 1,
            used: 0,
            grants: Vec::new(),
        };
        let subject = batch.subject();
        let approval = self
            .approvals
            .request(
                ROTATE_KIND,
                &subject,
                ROTATE_PURPOSE,
                &batch.digest,
                ttl.into(),
            )
            .await
            .map_err(Error::from_approval)?;
        let id = approval.id;
        let expires_at = approval.expires_at;
        batch.grants.push(Grant {
            id: id.clone(),
            expires: expires_at,
            claiming: false,
        });

        let note = format!("requested rotate {name} (approval {id})");
        uses.batches.push(batch);
        uses.note(note.clone());
        if let Err(error) = uses.save(self.state) {
            let batch = uses.batches.pop().expect("batch was just added");
            for grant in batch.grants {
                let _ = self.approvals.cancel(&grant.id).await;
            }
            return Err(error);
        }
        self.notify(&note).await;

        Ok(json!({
            "name": name,
            "generation": generation,
            "checklist": checklist,
            "id": id,
            "expires_at": expires_at,
            "next": [
                format!("oxidepm approvals show {id}"),
                format!("oxidepm approvals approve {id}"),
                format!("oxidepm secrets rotate-apply {id}"),
            ],
        }))
    }

    pub async fn rotate_apply(&self, uses: &mut Uses, id: &str) -> Result<Value, Error> {
        let result = self.apply_rotation(uses, id).await;
        match &result {
            Ok(_) => {}
            Err(Error::UsesFile | Error::PolicyChanged | Error::RotationsFile) => {}
            Err(Error::RotateWrite) => {
                // State may be read-only; keep the original write error if saving the note fails.
                let _ = self
                    .record(
                        uses,
                        format!("rotate-apply failed (approval {})", crate::audit_id(id)),
                    )
                    .await;
            }
            Err(_) => {
                self.record(
                    uses,
                    format!("rotate-apply refused (approval {})", crate::audit_id(id)),
                )
                .await?;
            }
        }
        result
    }

    async fn apply_rotation(&self, uses: &mut Uses, id: &str) -> Result<Value, Error> {
        let (batch_index, grant_index) = uses.locate(id)?;
        let Recipient::Rotate {
            generation: bound_gen,
        } = uses.batches[batch_index].target
        else {
            return Err(Error::Binding);
        };
        if uses.batches[batch_index]
            .grants
            .iter()
            .any(|grant| grant.claiming && grant.id != id)
        {
            return Err(Error::ClaimInProgress);
        }

        let batch = &uses.batches[batch_index];
        let grant = &batch.grants[grant_index];
        let approval = self.show(batch, grant).await?;

        let policy = Policy::load(self.state);
        if policy
            .as_ref()
            .ok()
            .and_then(|policy| rotation_binding_digest(policy, &batch.name, bound_gen))
            .as_ref()
            != Some(&batch.digest)
        {
            let batch = uses.batches.remove(batch_index);
            let id = &batch.grants[grant_index].id;
            self.record(
                uses,
                format!("policy changed: {} (approval {id})", batch.name),
            )
            .await?;
            for grant in &batch.grants {
                let _ = self.approvals.cancel(&grant.id).await;
            }
            return Err(Error::PolicyChanged);
        }

        let policy = policy?;
        let mut rotations = Rotations::load(self.state)?;
        if rotations.generation(&batch.name) != bound_gen {
            let batch = uses.batches.remove(batch_index);
            let id = &batch.grants[grant_index].id;
            self.record(
                uses,
                format!("rotation binding expired: {} (approval {id})", batch.name),
            )
            .await?;
            for grant in &batch.grants {
                let _ = self.approvals.cancel(&grant.id).await;
            }
            return Err(Error::Binding);
        }

        if approval.state != ApprovalState::Approved {
            return Err(Error::NotApproved(approval.state));
        }

        let name = batch.name.clone();
        let entry = policy.entry(&name).ok_or(Error::PolicyChanged)?;
        let rotate_len = entry.rotate_length().ok_or(Error::InvalidPolicy)?;
        let plan = envfile::plan_rotate(self.state, entry).map_err(Error::Backend)?;

        let (salt_bytes, salt_hex) = match rotations.secrets.get(&name) {
            Some(existing) => (decode_salt(&existing.salt)?, existing.salt.clone()),
            None => {
                let mut raw = Zeroizing::new([0u8; 32]);
                getrandom(&mut *raw, GetRandomFlags::empty()).map_err(|_| Error::RotateWrite)?;
                let hex = encode_hex(&*raw);
                (raw, hex)
            }
        };
        let previous_marker = hmac_marker(&salt_bytes, &plan.old_value);

        let (new_bytes, new_marker) = loop {
            let candidate = generate_secret(rotate_len)?;
            if candidate.as_slice() == plan.old_value.as_slice() {
                continue;
            }
            let marker = hmac_marker(&salt_bytes, &candidate);
            if marker == previous_marker {
                continue;
            }
            let file_bytes = plan.replace(&candidate).map_err(Error::Backend)?;
            break (file_bytes, marker);
        };

        // Write and fsync the new 0600 temp file before claiming the approval so a pre-consume
        // write failure leaves the approval usable and drops the temp file.
        let staged = self.state.stage_private(&plan.file_name, &new_bytes)?;
        drop(new_bytes);
        drop(plan.old_value);

        uses.batches[batch_index].grants[grant_index].claiming = true;
        uses.save(self.state)?;
        let batch = &uses.batches[batch_index];
        if let Err(error) = self
            .approvals
            .consume(id, ROTATE_KIND, &batch.subject(), &batch.digest)
            .await
        {
            if is_immediate_refusal(&error) {
                uses.batches[batch_index].grants[grant_index].claiming = false;
                let _ = uses.save(self.state);
            }
            return Err(Error::from_approval(error));
        }

        // From here on the approval is spent, even if the rename or metadata save fails.
        if let Err(error) = staged.commit(&plan.file_name) {
            uses.remove(batch_index, grant_index);
            let _ = self
                .record(
                    uses,
                    format!("rotate failed after claim: {name} (approval {id})"),
                )
                .await;
            return Err(error);
        }

        let new_generation = bound_gen.checked_add(1).ok_or(Error::RotationsFile)?;
        let rotated_at = Timestamp::now();
        rotations.secrets.insert(
            name.clone(),
            RotationRecord {
                generation: new_generation,
                rotated_at,
                salt: salt_hex,
                marker: new_marker,
                previous_marker,
            },
        );
        if let Err(error) = rotations.save(self.state) {
            uses.remove(batch_index, grant_index);
            let _ = self
                .record(
                    uses,
                    format!("rotate metadata failed after claim: {name} (approval {id})"),
                )
                .await;
            return Err(error);
        }

        uses.remove(batch_index, grant_index);
        self.record(
            uses,
            format!("rotated {name} (approval {id}): generation {new_generation}"),
        )
        .await?;

        Ok(json!({
            "id": id,
            "name": name,
            "state": "rotated",
            "generation": new_generation,
            "rotated_at": rotated_at,
        }))
    }
}

fn parse_rotate_options(args: &[&str]) -> Result<Option<u32>, Error> {
    match args {
        [] => Ok(None),
        ["--ttl", value] => value
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or(Error::InvalidCommand),
        _ => Err(Error::InvalidCommand),
    }
}

fn generate_secret(len: usize) -> Result<Zeroizing<Vec<u8>>, Error> {
    let mut out = Zeroizing::new(Vec::with_capacity(len));
    let mut buf = Zeroizing::new([0u8; 64]);
    // 62 * 4 = 248: reject values >= 248 so every byte in 0..248 maps uniformly to 0..62.
    while out.len() < len {
        getrandom(&mut *buf, GetRandomFlags::empty()).map_err(|_| Error::RotateWrite)?;
        for &byte in buf.iter() {
            if byte < 248 {
                out.push(ALPHABET[(byte % 62) as usize]);
                if out.len() == len {
                    break;
                }
            }
        }
    }
    Ok(out)
}

fn hmac_marker(salt: &[u8; 32], value: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(salt).expect("HMAC-SHA256 accepts a 32-byte key");
    mac.update(value);
    let tag = mac.finalize().into_bytes();
    encode_hex(&tag[..8])
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn decode_salt(hex: &str) -> Result<Zeroizing<[u8; 32]>, Error> {
    if !is_lower_hex(hex, 64) {
        return Err(Error::RotationsFile);
    }
    let mut out = Zeroizing::new([0u8; 32]);
    for (index, slot) in out.iter_mut().enumerate() {
        let pair = &hex[index * 2..index * 2 + 2];
        *slot = u8::from_str_radix(pair, 16).map_err(|_| Error::RotationsFile)?;
    }
    Ok(out)
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_secrets_have_exact_length_and_alphanumeric_charset() {
        let first = generate_secret(32).unwrap();
        let second = generate_secret(32).unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.iter().all(|b| b.is_ascii_alphanumeric()));
        assert_ne!(first.as_slice(), second.as_slice());
    }

    #[test]
    fn hmac_marker_is_deterministic_16_hex_chars_and_salt_bound() {
        let salt_a = [0x11u8; 32];
        let salt_b = [0x22u8; 32];
        let m1 = hmac_marker(&salt_a, b"sample-value-a");
        let m2 = hmac_marker(&salt_a, b"sample-value-a");
        let m3 = hmac_marker(&salt_a, b"sample-value-b");
        let m4 = hmac_marker(&salt_b, b"sample-value-a");
        assert!(is_lower_hex(&m1, 16));
        assert_eq!(m1, m2);
        assert_ne!(m1, m3);
        assert_ne!(m1, m4);
    }

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn at(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_unix(secs, nanos).unwrap()
    }

    fn parts(time: Timestamp) -> (i64, u32) {
        (time.unix_seconds(), time.subsec_nanos())
    }

    #[test]
    fn rotation_record_pins_auto_si_z_and_relaxed_parse() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        for ((secs, nanos), want) in [
            ((BASE, 0), "2026-12-10T12:34:56Z"),
            ((BASE, 120_000_000), "2026-12-10T12:34:56.120Z"),
            ((BASE, 123_400_000), "2026-12-10T12:34:56.123400Z"),
            ((BASE, 123_456_780), "2026-12-10T12:34:56.123456780Z"),
            ((BASE, 123_456_789), "2026-12-10T12:34:56.123456789Z"),
            ((0, 0), "1970-01-01T00:00:00Z"),
        ] {
            let record = RotationRecord {
                generation: 1,
                rotated_at: at(secs, nanos),
                salt: "0".repeat(64),
                marker: "a".repeat(16),
                previous_marker: "b".repeat(16),
            };
            let val = serde_json::to_value(&record).unwrap();
            assert_eq!(val["rotated_at"], want, "nanos={nanos}");
        }

        cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
            let raw = serde_json::json!({
                "generation": 1,
                "rotated_at": text,
                "salt": "0".repeat(64),
                "marker": "a".repeat(16),
                "previous_marker": "b".repeat(16),
            });
            serde_json::from_value::<RotationRecord>(raw)
                .ok()
                .map(|r| parts(r.rotated_at))
        });
    }
}
