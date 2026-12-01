//! Agent pool data from the source file and active holds from the daemon.

use chrono::{DateTime, FixedOffset, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sources::clean_text;

#[derive(Default, Deserialize, Serialize)]
pub struct AgentData {
    slots: Vec<Slot>,
    resets: Vec<Reset>,
    #[serde(skip_deserializing)]
    pub holds: Vec<Hold>,
}

#[derive(Deserialize, Serialize)]
struct Slot {
    pool: String,
    used: u64,
    max: u64,
}

#[derive(Deserialize, Serialize)]
struct Reset {
    agent: String,
    resets_at: DateTime<FixedOffset>,
}

#[derive(Deserialize)]
struct Snapshot {
    id: u32,
    name: String,
    hold_reason: Option<String>,
    hold_until: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
pub struct Hold {
    app: String,
    id: u32,
    reason: String,
    until: Option<DateTime<Utc>>,
    source: &'static str,
}

impl Hold {
    pub fn read(snapshots: &Value) -> Option<Vec<Self>> {
        let rows = Vec::<Snapshot>::deserialize(snapshots).ok()?;
        Some(
            rows.into_iter()
                .filter_map(|row| {
                    let mut reason = row.hold_reason?;
                    // Remove directional formatting controls from displayed reasons.
                    reason.retain(|ch| {
                        !matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                    });
                    Some(Self {
                        app: clean_text(&row.name),
                        id: row.id,
                        reason: clean_text(reason.trim()),
                        until: row.hold_until,
                        source: "daemon",
                    })
                })
                .collect(),
        )
    }
}
