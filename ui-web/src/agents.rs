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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    fn agent_resets_and_holds_pin_serialization_and_relaxed_parse() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z

        // resets_at keeps non-zero offsets and AutoSi precision, and turns +00:00 / -00:00 into Z
        for (input, want) in [
            ("2026-12-10T12:34:56Z", "2026-12-10T12:34:56Z"),
            ("2026-12-10T12:34:56.120Z", "2026-12-10T12:34:56.120Z"),
            ("2026-12-10T12:34:56.123400Z", "2026-12-10T12:34:56.123400Z"),
            (
                "2026-12-10T12:34:56.123456780Z",
                "2026-12-10T12:34:56.123456780Z",
            ),
            (
                "2026-12-10T12:34:56.123456789Z",
                "2026-12-10T12:34:56.123456789Z",
            ),
            ("2026-12-10T12:34:56+00:00", "2026-12-10T12:34:56Z"),
            ("2026-12-10T12:34:56-00:00", "2026-12-10T12:34:56Z"),
            ("2026-12-10T14:34:56+02:00", "2026-12-10T14:34:56+02:00"),
            (
                "2026-12-10T14:34:56.12+02:00",
                "2026-12-10T14:34:56.120+02:00",
            ),
            (
                "2026-12-10T14:34:56.1234+02:00",
                "2026-12-10T14:34:56.123400+02:00",
            ),
            (
                "2026-12-10T14:34:56.12345678+02:00",
                "2026-12-10T14:34:56.123456780+02:00",
            ),
            (
                "2026-12-10T14:34:56.123456789+02:00",
                "2026-12-10T14:34:56.123456789+02:00",
            ),
            (
                "2026-12-10 05:34:56.12 -0700",
                "2026-12-10T05:34:56.120-07:00",
            ),
            ("2026-12-10 12:34:56 UTC", "2026-12-10T12:34:56Z"),
            (
                "2026-12-10T12:34:56−07:00",
                "2026-12-10T12:34:56-07:00",
            ),
            (
                "2026-12-10T18:19:56+05:45",
                "2026-12-10T18:19:56+05:45",
            ),
            (
                "2026-12-10T12:34:56+05::30",
                "2026-12-10T12:34:56+05:30",
            ),
        ] {
            let parsed: AgentData = serde_json::from_value(json!({
                "slots": [],
                "resets": [{ "agent": "worker", "resets_at": input }]
            }))
            .unwrap_or_else(|e| panic!("failed to parse {input:?}: {e}"));
            let out = serde_json::to_value(&parsed).unwrap();
            assert_eq!(out["resets"][0]["resets_at"], want, "input={input:?}");
        }

        // resets_at deserialisation uses the relaxed profile
        cases::check_timestamp_acceptance(cases::Profile::Relaxed, |text| {
            serde_json::from_value::<AgentData>(json!({
                "slots": [],
                "resets": [{ "agent": "worker", "resets_at": text }]
            }))
            .is_ok()
        });

        // Hold::until serialises as AutoSi Z and Snapshot::hold_until parses relaxed
        for ((secs, nanos), want) in [
            ((BASE, 0), "2026-12-10T12:34:56Z"),
            ((BASE, 120_000_000), "2026-12-10T12:34:56.120Z"),
            ((BASE, 123_400_000), "2026-12-10T12:34:56.123400Z"),
            ((BASE, 123_456_780), "2026-12-10T12:34:56.123456780Z"),
            ((BASE, 123_456_789), "2026-12-10T12:34:56.123456789Z"),
        ] {
            let hold = Hold {
                app: "api".into(),
                id: 1,
                reason: "maint".into(),
                until: Some(at(secs, nanos)),
                source: "daemon",
            };
            assert_eq!(serde_json::to_value(&hold).unwrap()["until"], want);
        }

        cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
            let snap: Snapshot = serde_json::from_value(json!({
                "id": 1,
                "name": "api",
                "hold_reason": "maint",
                "hold_until": text
            }))
            .ok()?;
            snap.hold_until.map(parts)
        });
    }
}
