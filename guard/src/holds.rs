use std::collections::BTreeMap;
use std::io;

use chrono::{DateTime, Utc};
use oxidepm_adapter_proto::{messages::ActorView, text::has_control};
use serde::{Deserialize, Serialize};

use crate::config::valid_tag;

const EXPIRY_HISTORY_LIMIT: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldRule {
    pub tag: String,
    pub reason: String,
    pub owner: ActorView,
    pub expires_at: DateTime<Utc>,
}

impl HoldRule {
    pub fn is_usage_owned(&self) -> bool {
        self.owner.class == "system" && self.owner.label.starts_with("usage:")
    }

    pub fn validate(&self, now: DateTime<Utc>) -> io::Result<()> {
        if self.expires_at <= now {
            return Err(invalid("hold expiry must be in the future"));
        }
        if !valid_tag(&self.tag) {
            return Err(invalid("hold needs a valid Guard tag"));
        }
        if self.reason.trim().is_empty()
            || self.reason.trim().len() > 256
            || has_control(&self.reason, false)
            || self.reason.contains(['\u{2028}', '\u{2029}'])
        {
            return Err(invalid(
                "hold reason must be one nonempty line of at most 256 bytes",
            ));
        }
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Holds {
    pub(crate) active: Vec<HoldRule>,
    pub(crate) expired: Vec<HoldRule>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) apps: BTreeMap<u32, AppHold>,
}

impl Holds {
    pub(crate) fn is_empty(&self) -> bool {
        self.active.is_empty() && self.expired.is_empty() && self.apps.is_empty()
    }

    pub(crate) fn expire(&mut self, now: DateTime<Utc>) {
        let mut expired: Vec<_> = self
            .active
            .extract_if(.., |hold| hold.expires_at <= now)
            .collect();
        expired.sort_by_key(|hold| hold.expires_at);
        self.expired.extend(expired);
        let excess = self.expired.len().saturating_sub(EXPIRY_HISTORY_LIMIT);
        self.expired.drain(..excess);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppHold {
    pub name: String,
    pub tag: String,
    pub reason: String,
    pub expires_at: DateTime<Utc>,
}
