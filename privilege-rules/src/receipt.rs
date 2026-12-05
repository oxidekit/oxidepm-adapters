use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use oxidepm_adapter_kit::state::StateDir;
use serde::{Deserialize, Serialize};

use crate::{is_missing, Fault, MAX_STATE_BYTES, STATE};

const FILE: &str = "receipt.json";

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Receipt {
    pub checked: Option<Checked>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Checked {
    pub digest: String,
    pub at: DateTime<Utc>,
    pub rule_expiries: BTreeMap<String, DateTime<Utc>>,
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
}
