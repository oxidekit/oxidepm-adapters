//! Timestamp metadata for journal entries. The primary journal encoding is unchanged.

use std::io::{self, Read};
use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

use crate::files::{invalid, PrivateDir};
use crate::journal::Record;

const DIR: &str = "event-times";
const MAX_RECORD_BYTES: usize = 512;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EventTime {
    journal_sha256: String,
    event_at: DateTime<Utc>,
}

pub(crate) struct EventTimes(Option<PrivateDir>);

impl EventTimes {
    pub(crate) fn open(ledger_dir: &Path) -> io::Result<Self> {
        Ok(Self(PrivateDir::open(ledger_dir)?.child(DIR, false)?))
    }

    pub(crate) fn get(&self, sha256: &str) -> io::Result<Option<u64>> {
        let Some(dir) = &self.0 else { return Ok(None) };
        let Some(file) = dir.file(sha256, OFlags::RDONLY)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take((MAX_RECORD_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(invalid("event timestamp record is too large"));
        }
        let record = Record::<EventTime>::decode(&bytes)?;
        if record.entry.journal_sha256 != sha256 {
            return Err(invalid("event timestamp journal checksum mismatch"));
        }
        u64::try_from(record.entry.event_at.timestamp_millis())
            .map(Some)
            .map_err(|_| invalid("event timestamp precedes the Unix epoch"))
    }

    pub(crate) fn write(ledger_dir: &Path, sha256: &str, now: u64) -> io::Result<()> {
        let event_at = date_time(now).ok_or_else(|| invalid("event timestamp is out of range"))?;
        let line = Record::new(EventTime {
            journal_sha256: sha256.into(),
            event_at,
        })?
        .line()?;
        let dir = PrivateDir::open(ledger_dir)?
            .child(DIR, true)?
            .ok_or_else(|| invalid("event timestamp directory is missing"))?;
        // Publish the timestamp before the primary record. Replay only looks up
        // timestamps for complete, verified journal entries.
        dir.write_atomic(sha256, &line)
    }
}

pub(crate) fn display_time(ms: u64) -> String {
    date_time(ms).map_or_else(
        || format!("{ms} ms since the Unix epoch"),
        |at| {
            let precision = if ms.is_multiple_of(1000) {
                SecondsFormat::Secs
            } else {
                SecondsFormat::Millis
            };
            at.to_rfc3339_opts(precision, true)
        },
    )
}

fn date_time(ms: u64) -> Option<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp_millis(i64::try_from(ms).ok()?)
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
    fn event_time_display_and_serde_are_pinned() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z

        assert_eq!(display_time(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            display_time(1_796_906_096_000),
            "2026-12-10T12:34:56Z"
        );
        assert_eq!(
            display_time(1_796_906_096_120),
            "2026-12-10T12:34:56.120Z"
        );
        assert_eq!(
            display_time(1_796_906_096_123),
            "2026-12-10T12:34:56.123Z"
        );
        assert_eq!(
            display_time(1_796_906_096_001),
            "2026-12-10T12:34:56.001Z"
        );
        assert_eq!(
            display_time(u64::MAX),
            format!("{} ms since the Unix epoch", u64::MAX)
        );

        for ((secs, nanos), want) in [
            ((BASE, 0), "2026-12-10T12:34:56Z"),
            ((BASE, 120_000_000), "2026-12-10T12:34:56.120Z"),
            ((BASE, 123_400_000), "2026-12-10T12:34:56.123400Z"),
            ((BASE, 123_456_780), "2026-12-10T12:34:56.123456780Z"),
            ((BASE, 123_456_789), "2026-12-10T12:34:56.123456789Z"),
            ((0, 0), "1970-01-01T00:00:00Z"),
        ] {
            let entry = EventTime {
                journal_sha256: "a".repeat(64),
                event_at: at(secs, nanos),
            };
            let val = serde_json::to_value(&entry).unwrap();
            assert_eq!(val["event_at"], want, "nanos={nanos}");
        }

        cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
            let raw = serde_json::json!({
                "journal_sha256": "a".repeat(64),
                "event_at": text,
            });
            serde_json::from_value::<EventTime>(raw)
                .ok()
                .map(|e| parts(e.event_at))
        });
    }
}
