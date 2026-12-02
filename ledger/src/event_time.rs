//! Timestamp metadata for journal entries. The primary journal encoding is unchanged.

use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::files::{invalid, PrivateDir};
use crate::journal::Record;

const DIR: &str = "event-times";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EventTime {
    journal_sha256: String,
    event_at: DateTime<Utc>,
}

pub(crate) struct EventTimes;

impl EventTimes {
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

fn date_time(ms: u64) -> Option<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp_millis(i64::try_from(ms).ok()?)
}
