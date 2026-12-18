//! Private known tests, recent history and the full result of the latest scan.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use chrono::{Days, NaiveDate};
use serde::{Deserialize, Serialize};

use super::ScanResult;
use crate::files::{check_private_dir, invalid, open_private, private_dir, replace_private};
use crate::record::now_ms;
use crate::summary::clean_text;
use crate::verbs::usage;

const KEEP_SCANS: usize = 200;
const HISTORY_TESTS: usize = 2000;
const HISTORY_LINE_BYTES: u64 = 2 * 1024 * 1024;
const KNOWN_LIMIT: usize = 1000;
const KNOWN_BYTES: u64 = 2 * 1024 * 1024;

pub(super) struct Store {
    dir: PathBuf,
    lock: Option<File>,
}

impl Store {
    pub(super) fn at(state: &Path, name: &str) -> Self {
        Self {
            dir: state.join("flaky").join(name),
            lock: None,
        }
    }

    pub(super) fn lock(&mut self) -> io::Result<()> {
        let parent = self
            .dir
            .parent()
            .ok_or_else(|| invalid("missing scan directory"))?;
        private_dir(parent)?;
        private_dir(&self.dir)?;
        let file = open_private(
            &self.dir.join("scan.lock"),
            OpenOptions::new().write(true).create(true).truncate(false),
        )?;
        match file.try_lock() {
            Ok(()) => self.lock = Some(file),
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::other("this scan name is already in use"))
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
        Ok(())
    }

    fn open(&self, name: &str) -> io::Result<Option<File>> {
        let parent = self
            .dir
            .parent()
            .ok_or_else(|| invalid("missing scan directory"))?;
        for dir in [parent, self.dir.as_path()] {
            if let Err(error) = check_private_dir(dir) {
                if error.kind() == io::ErrorKind::NotFound {
                    return Ok(None);
                }
                return Err(error);
            }
        }
        match open_private(&self.dir.join(name), OpenOptions::new().read(true)) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn known(&self) -> io::Result<BTreeMap<String, Known>> {
        let Some(file) = self.open("known.json")? else {
            return Ok(BTreeMap::new());
        };
        if file.metadata()?.len() > KNOWN_BYTES {
            return Err(invalid("known test list is too large"));
        }
        let list: Vec<Known> = serde_json::from_reader(file.take(KNOWN_BYTES))?;
        Ok(list
            .into_iter()
            .map(|test| (test.test.clone(), test))
            .collect())
    }

    pub(super) fn save_known(&self, list: BTreeMap<String, Known>) -> io::Result<()> {
        if list.len() > KNOWN_LIMIT {
            return Err(usage("a scan can have at most 1000 known tests"));
        }
        let list: Vec<_> = list.into_values().collect();
        replace_private(&self.dir.join("known.json"), |file| {
            serde_json::to_writer(file, &list).map_err(io::Error::from)
        })
    }

    pub(super) fn history(&self) -> io::Result<Option<History>> {
        self.open("history.jsonl")?.map(History::new).transpose()
    }

    pub(super) fn save(&self, result: &ScanResult) -> io::Result<()> {
        let record = HistoryRow::new(result);
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        let path = self.dir.join("history.jsonl");
        if let Some(mut history) = self.history()? {
            if history.rows.len() == KEEP_SCANS {
                let start = history.rows[1].start;
                let len = history.complete_len - start;
                history.file.seek(SeekFrom::Start(start))?;
                replace_private(&path, |temp| {
                    if io::copy(&mut history.file.take(len), temp)? != len {
                        return Err(invalid("scan history was truncated"));
                    }
                    temp.write_all(&line)
                })?;
            } else {
                append(&path, history.complete_len, &line)?;
            }
        } else {
            append(&path, 0, &line)?;
            File::open(&self.dir)?.sync_all()?;
        }
        replace_private(&self.dir.join("latest-scan.json"), |file| {
            serde_json::to_writer(file, result).map_err(io::Error::from)
        })
    }
}

fn append(path: &Path, complete_len: u64, bytes: &[u8]) -> io::Result<()> {
    let mut file = open_private(path, OpenOptions::new().append(true).create(true))?;
    if file.metadata()?.len() != complete_len {
        file.set_len(complete_len)?;
    }
    file.write_all(bytes)?;
    file.sync_data()
}

impl Drop for Store {
    fn drop(&mut self) {
        if let Some(lock) = &self.lock {
            let _ = lock.unlock();
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Known {
    pub(super) test: String,
    pub(super) reason: String,
    pub(super) expires: NaiveDate,
    pub(super) added_ms: u64,
}

impl Known {
    pub(super) fn new(
        test: String,
        reason: &str,
        expires: &str,
        today: NaiveDate,
    ) -> io::Result<Self> {
        if reason.trim().is_empty() || reason.chars().count() > 200 {
            return Err(usage("--reason must have 1 to 200 characters"));
        }
        let reason = clean_text(reason);
        if reason.trim().is_empty() {
            return Err(usage("--reason must have 1 to 200 characters"));
        }
        let expiry = NaiveDate::parse_from_str(expires, "%Y-%m-%d")
            .ok()
            .filter(|date| expires.len() == 10 && date.format("%Y-%m-%d").to_string() == expires)
            .ok_or_else(|| usage("--expires must be a date in YYYY-MM-DD format"))?;
        let last = today
            .checked_add_days(Days::new(90))
            .ok_or_else(|| invalid("invalid current date"))?;
        if expiry > last {
            return Err(usage("--expires may be at most 90 days ahead"));
        }
        Ok(Self {
            test,
            reason,
            expires: expiry,
            added_ms: now_ms(),
        })
    }
}

#[derive(Deserialize, Serialize)]
struct HistoryRow {
    time_ms: u64,
    runs: u16,
    requested: u16,
    incomplete: bool,
    passed: bool,
    observed: bool,
    tests: BTreeMap<String, u16>,
}

impl HistoryRow {
    fn new(result: &ScanResult) -> Self {
        let tests = result
            .tests
            .iter()
            .take(HISTORY_TESTS)
            .map(|test| (test.name.clone(), test.passed))
            .collect();
        Self {
            time_ms: now_ms(),
            runs: result.runs_done,
            requested: result.runs_requested,
            incomplete: result.incomplete,
            passed: result.passed(),
            observed: result.runs.iter().all(|run| run.status == "parsed"),
            tests,
        }
    }
}

#[derive(Serialize)]
pub(super) struct HistorySummary {
    pub(super) time_ms: u64,
    pub(super) runs: u16,
    pub(super) requested: u16,
    pub(super) incomplete: bool,
    pub(super) passed: bool,
    tests: usize,
}

pub(super) struct History {
    file: File,
    rows: VecDeque<Range<u64>>,
    complete_len: u64,
}

impl History {
    fn new(file: File) -> io::Result<Self> {
        use std::os::unix::fs::FileExt;

        let len = file.metadata()?.len();
        if len > KEEP_SCANS as u64 * HISTORY_LINE_BYTES {
            return Err(invalid("scan history is too large"));
        }
        let mut reader = BufReader::new((&file).take(len));
        let mut rows = VecDeque::new();
        let mut offset = 0;
        loop {
            let len_read = reader.skip_until(b'\n')? as u64;
            if len_read == 0 {
                break;
            }
            if len_read > HISTORY_LINE_BYTES {
                return Err(invalid("scan history row is too large"));
            }
            let end = offset + len_read;
            if end == len {
                let mut last = [0_u8; 1];
                file.read_exact_at(&mut last, end - 1)?;
                if last[0] != b'\n' {
                    break;
                }
            }
            if rows.len() == KEEP_SCANS {
                rows.pop_front();
            }
            rows.push_back(offset..end);
            offset = end;
        }
        Ok(Self {
            file,
            rows,
            complete_len: offset,
        })
    }

    fn row(&mut self, range: Range<u64>) -> io::Result<HistoryRow> {
        self.file.seek(SeekFrom::Start(range.start))?;
        Ok(serde_json::from_reader(
            (&self.file).take(range.end - range.start),
        )?)
    }

    pub(super) fn previous_passes(&mut self) -> io::Result<BTreeSet<String>> {
        let Some(last) = self.rows.back().cloned() else {
            return Ok(BTreeSet::new());
        };
        let row = self.row(last)?;
        if row.incomplete || !row.observed || row.runs == 0 {
            return Ok(BTreeSet::new());
        }
        Ok(row
            .tests
            .into_iter()
            .filter(|(_, passed)| *passed == row.runs)
            .map(|(name, _)| name)
            .collect())
    }

    pub(super) fn summaries(&mut self, last: usize) -> io::Result<Vec<HistorySummary>> {
        let selected: Vec<_> = self
            .rows
            .iter()
            .skip(self.rows.len().saturating_sub(last))
            .cloned()
            .collect();
        selected
            .into_iter()
            .map(|range| {
                let row = self.row(range)?;
                Ok(HistorySummary {
                    time_ms: row.time_ms,
                    runs: row.runs,
                    requested: row.requested,
                    incomplete: row.incomplete,
                    passed: row.passed,
                    tests: row.tests.len(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_200_scans_and_trims_an_incomplete_tail() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::at(root.path(), "fixture");
        store.lock().unwrap();
        let mut result = ScanResult {
            runs_requested: 200,
            runs_done: 2,
            incomplete: true,
            unparsed: 0,
            runs: vec![],
            tests: vec![],
            expired_known: vec![],
        };
        for n in 0..205 {
            result.runs_done = n % 200;
            store.save(&result).unwrap();
        }
        let path = store.dir.join("history.jsonl");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().lines().count(),
            KEEP_SCANS
        );
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"time_ms\":")
            .unwrap();
        result.runs_done = 88;
        store.save(&result).unwrap();
        let keep = store
            .history()
            .unwrap()
            .unwrap()
            .summaries(KEEP_SCANS)
            .unwrap();
        assert_eq!(keep.len(), KEEP_SCANS);
        assert_eq!(keep.first().unwrap().runs, 6);
        assert_eq!(keep.last().unwrap().runs, 88);
        assert!(keep.iter().all(|row| row.incomplete));
    }

    #[test]
    fn dates_allow_ninety_days_and_require_the_documented_format() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        assert!(Known::new("name".into(), "reason", "2027-03-03", now).is_ok());
        assert!(Known::new("name".into(), "reason", "2027-03-04", now).is_err());
        assert!(Known::new("name".into(), "reason", "2027-3-03", now).is_err());
        assert!(Known::new("name".into(), "\n", "2027-03-03", now).is_err());
    }

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn day(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn ymd(date: NaiveDate) -> (i32, u32, u32) {
        use chrono::Datelike;
        (date.year(), date.month(), date.day())
    }

    #[test]
    fn known_expires_pins_strict_ymd_and_serde() {
        // today + 90 days == 9999-12-31, so every valid 4-digit YYYY-MM-DD in DATE_CASES fits.
        let far_today = day(9999, 10, 2);
        for &(text, _, pattern) in cases::DATE_CASES.iter().chain(cases::DATE_FAR_CASES) {
            let expected = pattern.filter(|&(y, m, d)| {
                (0..=9999).contains(&y)
                    && text.len() == 10
                    && format!("{y:04}-{m:02}-{d:02}") == text
            });
            let got = Known::new("t".into(), "reason", text, far_today)
                .ok()
                .map(|k| ymd(k.expires));
            assert_eq!(got, expected, "Known::new date case {text:?}");
        }

        // Leap-year 90-day boundary (2027-12-01 + 90 days == 2028-02-29)
        let leap_base = day(2027, 12, 1);
        assert!(Known::new("t".into(), "reason", "2028-02-29", leap_base).is_ok());
        assert!(Known::new("t".into(), "reason", "2028-03-01", leap_base).is_err());

        // Serialised JSON and Display output
        for (input, want) in [
            ((2026, 12, 10), "2026-12-10"),
            ((2028, 2, 29), "2028-02-29"),
            ((1, 1, 1), "0001-01-01"),
            ((9999, 12, 31), "9999-12-31"),
        ] {
            let entry = Known {
                test: "sample".into(),
                reason: "flaky".into(),
                expires: day(input.0, input.1, input.2),
                added_ms: 1,
            };
            assert_eq!(entry.expires.to_string(), want);
            let value = serde_json::to_value(&entry).unwrap();
            assert_eq!(value["expires"], want);
        }

        // Serde Deserialize follows the relaxed date profile.
        cases::check_date_reader(cases::DateProfile::Parse, |text| {
            let raw = serde_json::json!({
                "test": "sample",
                "reason": "flaky",
                "expires": text,
                "added_ms": 1
            });
            serde_json::from_value::<Known>(raw)
                .ok()
                .map(|k| ymd(k.expires))
        });
    }
}
