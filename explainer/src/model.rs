//! Bundle types and their validation. The reader validates every bundle it loads.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_BUNDLE_BYTES: usize = 32 * 1024;
pub const MAX_ITEMS: usize = 64;
pub const MAX_EVIDENCE_IDS: usize = 16;
pub const MAX_FACTS: usize = 16;
pub const MAX_HISTORY: usize = 32;
/// Longest token in any string field.
pub const MAX_TOKEN: usize = 64;
pub(crate) const MAX_KEY: usize = 32;
pub(crate) const MAX_ENUM: usize = 24;

#[derive(Debug)]
pub enum Error {
    Invalid(String),
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "invalid evidence bundle: {why}"),
            Self::Io(err) => write!(f, "evidence bundle storage: {err}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

pub(crate) fn invalid(why: impl Into<String>) -> Error {
    Error::Invalid(why.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warning,
    Critical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Transition {
    New,
    Worsening,
    Resolved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Resolved,
    Wrong,
}

/// Counted facts, fixed-vocabulary values and ages. Keys and enum values are lowercase tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Facts {
    pub numbers: BTreeMap<String, u64>,
    pub enums: BTreeMap<String, String>,
    /// Ages in seconds.
    pub ages: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub id: String,
    pub kind: String,
    pub app: String,
    pub severity: Severity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<Transition>,
    pub first_seen: u64,
    pub last_seen: u64,
    pub facts: Facts,
    pub evidence_ids: Vec<String>,
}

/// Host numbers. Percentages are 0 to 100, load is in hundredths, disk is free MiB.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    pub load_centi: Option<u64>,
    pub mem_used_pct: Option<u64>,
    pub swap_used_pct: Option<u64>,
    pub disk_free_mib: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Verdicts {
    pub item_id: String,
    pub verdict: Verdict,
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    pub schema_version: u32,
    pub bundle_id: String,
    pub created: u64,
    /// Set when items or fields were left out to stay within the caps.
    pub truncated: bool,
    /// Items left out for size.
    pub dropped_items: u32,
    /// Fields that were replaced or removed because they did not fit the character set.
    pub scrubbed: u32,
    pub items: Vec<Item>,
    pub machine: Machine,
    pub history: Vec<Verdicts>,
}

pub(crate) fn token_ok(text: &str, max: usize, lower: bool) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text.bytes().all(|b| {
            b.is_ascii_digit()
                || b == b'_'
                || b.is_ascii_lowercase()
                || (!lower && (b.is_ascii_uppercase() || matches!(b, b'.' | b':' | b'-')))
        })
        && !oxidepm_adapter_sentinel::shapes::contains_secret_or_canary(text)
}

/// Sentinel ids join a rule kind and its app or host subject with a colon.
pub fn is_sentinel_item_id(id: &str) -> bool {
    let token = |value: &str| {
        !value.is_empty()
            && value.len() <= MAX_TOKEN
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    };
    if let Some(path) = id
        .strip_prefix("disk:")
        .filter(|path| path.starts_with('/'))
    {
        return path.len() < 4096 && !path.chars().any(char::is_control);
    }
    let Some((kind, subject)) = id.rsplit_once(':') else {
        return false;
    };
    if let Some(name) = kind.strip_prefix("log_pattern:") {
        return (1..=48).contains(&name.len())
            && name.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            })
            && subject
                .parse::<u32>()
                .is_ok_and(|number| number.to_string() == subject);
    }
    token(kind) && token(subject)
}

pub fn is_bundle_id(text: &str) -> bool {
    is_hashed_id(text, "b-")
}

pub(crate) fn is_hashed_id(text: &str, prefix: &str) -> bool {
    text.len() == 18
        && text.starts_with(prefix)
        && text[2..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn id_ok(text: &str) -> bool {
    token_ok(text, MAX_TOKEN, false)
}

impl Bundle {
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a bundle always serializes")
    }

    /// The id is a digest of the bundle with the id field empty.
    pub fn compute_id(&self) -> String {
        let mut copy = self.clone();
        copy.bundle_id = String::new();
        let digest = Sha256::digest(copy.to_bytes());
        format!("b-{}", hex(&digest[..8]))
    }

    pub fn validate(&self) -> Result<(), Error> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(invalid("unsupported schema version"));
        }
        if self.items.len() > MAX_ITEMS || self.history.len() > MAX_HISTORY {
            return Err(invalid("too many entries"));
        }
        for item in &self.items {
            for text in [&item.id, &item.kind, &item.app] {
                if !id_ok(text) {
                    return Err(invalid("a label is outside the allowed character set"));
                }
            }
            if item.evidence_ids.len() > MAX_EVIDENCE_IDS
                || !item.evidence_ids.iter().all(|id| id_ok(id))
            {
                return Err(invalid("evidence ids are outside the allowed limits"));
            }
            let facts = &item.facts;
            if facts.numbers.len() > MAX_FACTS
                || facts.enums.len() > MAX_FACTS
                || facts.ages.len() > MAX_FACTS
            {
                return Err(invalid("too many facts"));
            }
            let keys = facts
                .numbers
                .keys()
                .chain(facts.enums.keys())
                .chain(facts.ages.keys());
            if !keys.into_iter().all(|key| token_ok(key, MAX_KEY, true))
                || !facts.enums.values().all(|v| token_ok(v, MAX_ENUM, true))
            {
                return Err(invalid("a fact is outside the allowed character set"));
            }
        }
        if !self.history.iter().all(|entry| id_ok(&entry.item_id)) {
            return Err(invalid("a history id is outside the allowed character set"));
        }
        let encoded = self.to_bytes();
        if encoded.len() > MAX_BUNDLE_BYTES {
            return Err(invalid("bundle is over the size cap"));
        }
        if std::str::from_utf8(&encoded)
            .is_ok_and(oxidepm_adapter_sentinel::shapes::contains_secret_or_canary)
        {
            return Err(invalid("bundle contains secret-shaped or canary text"));
        }
        if self.bundle_id != self.compute_id() {
            return Err(invalid("bundle id does not match the content"));
        }
        Ok(())
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
