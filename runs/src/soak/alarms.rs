//! Store threshold and trend alarms and suppress repeated readings.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::store::{next_seq, read_log, Log};
use super::trend::AlarmValue;

const MAX_BYTES: usize = 256 * 1024;
const MAX_ALARMS: usize = 1000;
const REPEAT_MS: u64 = 3_600_000;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Alarm {
    pub(super) seq: u64,
    pub(super) t_ms: u64,
    pub(super) code: String,
    value: Option<f64>,
    threshold: Option<f64>,
}

impl Alarm {
    pub(super) fn note(&self, name: &str) -> String {
        let prefix = format!("soak {name} {}", self.code);
        match self.value {
            Some(value) if self.code.starts_with("trend.") => {
                format!("{prefix} slope {value} per hour")
            }
            Some(value) => format!("{prefix} value {value}"),
            None => prefix,
        }
    }
}

pub(super) fn read(state: &Path, name: &str) -> io::Result<Log<Alarm>> {
    read_log(state, name, "alarms.jsonl", MAX_BYTES)
}

impl Log<Alarm> {
    pub(super) fn alarm(&mut self, t_ms: u64, hit: AlarmValue) -> io::Result<Option<Alarm>> {
        if self
            .rows()
            .rev()
            .any(|row| row.code == hit.code && t_ms.saturating_sub(row.t_ms) < REPEAT_MS)
        {
            return Ok(None);
        }
        self.record(t_ms, hit.code, Some(hit.value), Some(hit.threshold))
            .map(Some)
    }

    pub(super) fn gone(&mut self, t_ms: u64) -> io::Result<Alarm> {
        self.record(t_ms, "process.gone", None, None)
    }

    fn record(
        &mut self,
        t_ms: u64,
        code: &str,
        value: Option<f64>,
        threshold: Option<f64>,
    ) -> io::Result<Alarm> {
        let seq = self
            .rows()
            .next_back()
            .map_or(Ok(1), |last| next_seq(last.seq))?;
        let alarm = Alarm {
            seq,
            t_ms,
            code: code.into(),
            value,
            threshold,
        };
        self.add(alarm.clone(), MAX_ALARMS)?;
        Ok(alarm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_an_alarm_only_after_one_hour_even_across_opens() {
        let state = tempfile::tempdir().unwrap();
        let _lock = super::super::store::Store::open(state.path(), "check", 0).unwrap();
        let hit = AlarmValue {
            code: "trend.rss",
            value: 60.0,
            threshold: 10.0,
        };
        let mut log = read(state.path(), "check").unwrap();
        let first = log.alarm(0, hit).unwrap().unwrap();
        assert_eq!(
            first.note("check"),
            "soak check trend.rss slope 60 per hour"
        );
        assert!(log.alarm(1, hit).unwrap().is_none());
        let mut log = read(state.path(), "check").unwrap();
        assert!(log.alarm(REPEAT_MS - 1, hit).unwrap().is_none());
        let second = log.alarm(REPEAT_MS, hit).unwrap().unwrap();
        assert_eq!(second.seq, 2);
    }
}
