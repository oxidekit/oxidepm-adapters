//! Private, bounded JSON Lines logs for a named soak.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::source::Sample;
use crate::files::{check_private_dir, invalid, open_private, private_dir};

const SERIES_BYTES: usize = 2 * 1024 * 1024;
const SERIES_POINTS: usize = 20_000;
const RECENT_MS: u64 = 6 * 60 * 60 * 1000;
const BUCKET_MS: u64 = 5 * 60 * 1000;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Point {
    pub(super) seq: u64,
    #[serde(flatten)]
    pub(super) sample: Sample,
    #[serde(default, skip_serializing_if = "is_false")]
    averaged: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

pub(super) struct Store {
    pub(super) series: Log<Point>,
    _lock: File,
}

fn named_dir(state: &Path, name: &str) -> PathBuf {
    state.join("soak").join(name)
}

pub(super) fn read_series(state: &Path, name: &str) -> io::Result<Log<Point>> {
    read_log(state, name, "series.jsonl", SERIES_BYTES)
}

pub(super) fn read_log<T: DeserializeOwned>(
    state: &Path,
    name: &str,
    file: &str,
    max_bytes: usize,
) -> io::Result<Log<T>> {
    let dir = named_dir(state, name);
    for parent in [state.join("soak"), dir.clone()] {
        if let Err(error) = check_private_dir(&parent) {
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(Log::empty(dir.join(file), max_bytes));
            }
            return Err(error);
        }
    }
    Log::read(dir.join(file), max_bytes)
}

impl Store {
    pub(super) fn open(state: &Path, name: &str, now: u64) -> io::Result<Self> {
        private_dir(&state.join("soak"))?;
        let dir = named_dir(state, name);
        private_dir(&dir)?;
        let lock = open_private(
            &dir.join("watch.lock"),
            OpenOptions::new().write(true).create(true).truncate(false),
        )?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::other("this soak already has an active watch"))
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
        let mut series = read_series(state, name)?;
        series.compact(now)?;
        Ok(Self {
            series,
            _lock: lock,
        })
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self._lock.unlock();
    }
}

impl Log<Point> {
    pub(super) fn last_disk_at(&self) -> Option<u64> {
        self.rows.iter().rev().find_map(|row| {
            row.value
                .sample
                .disk_sampled
                .then_some(row.value.sample.t_ms)
        })
    }

    pub(super) fn add_sample(&mut self, mut sample: Sample) -> io::Result<()> {
        let seq = match self.rows.back() {
            None => 1,
            Some(row) => {
                sample.t_ms = sample.t_ms.max(row.value.sample.t_ms);
                next_seq(row.value.seq)?
            }
        };
        let now = sample.t_ms;
        let row = Line::encode(Point {
            seq,
            sample,
            averaged: false,
        })?;
        if self.bytes + row.bytes.len() > self.max_bytes || self.rows.len() == SERIES_POINTS {
            self.compact(now)?;
        }
        self.push(row, SERIES_POINTS)
    }

    fn compact(&mut self, now: u64) -> io::Result<()> {
        let boundary = now.saturating_sub(RECENT_MS) / BUCKET_MS * BUCKET_MS;
        if !self
            .rows
            .iter()
            .take_while(|row| row.value.sample.t_ms < boundary)
            .any(|row| !row.value.averaged && !row.value.sample.gone)
        {
            return Ok(());
        }
        let mut points = VecDeque::new();
        let mut bucket = Bucket::default();
        for row in &self.rows {
            let point = &row.value;
            let stamp = point.sample.t_ms / BUCKET_MS;
            if bucket.stamp != stamp || point.averaged || point.sample.gone {
                if let Some(mean) = bucket.finish() {
                    points.push_back(Line::encode(mean)?);
                }
            }
            if point.sample.t_ms >= boundary || point.averaged || point.sample.gone {
                points.push_back(Line::encode(point.clone())?);
            } else {
                bucket.add(point, stamp);
            }
        }
        if let Some(mean) = bucket.finish() {
            points.push_back(Line::encode(mean)?);
        }
        self.replace(points)
    }
}

#[derive(Default)]
struct Bucket {
    stamp: u64,
    last: Option<Point>,
    sums: [u128; 4],
    counts: [u64; 4],
}

impl Bucket {
    fn add(&mut self, point: &Point, stamp: u64) {
        self.stamp = stamp;
        let s = &point.sample;
        for (i, value) in [s.rss_bytes, s.fds, s.disk_bytes, s.probe_ms]
            .into_iter()
            .enumerate()
        {
            if let Some(value) = value {
                self.sums[i] += u128::from(value);
                self.counts[i] += 1;
            }
        }
        self.last = Some(point.clone());
    }

    fn finish(&mut self) -> Option<Point> {
        let mut point = self.last.take()?;
        let means: [Option<u64>; 4] = std::array::from_fn(|i| {
            let count = u128::from(self.counts[i]);
            (self.sums[i] + count / 2)
                .checked_div(count)
                .map(|mean| mean as u64)
        });
        [
            point.sample.rss_bytes,
            point.sample.fds,
            point.sample.disk_bytes,
            point.sample.probe_ms,
        ] = means;
        point.averaged = true;
        *self = Self::default();
        Some(point)
    }
}

pub(super) fn next_seq(seq: u64) -> io::Result<u64> {
    seq.checked_add(1)
        .ok_or_else(|| invalid("soak sequence exhausted"))
}

struct Line<T> {
    value: T,
    bytes: Vec<u8>,
}

impl<T: Serialize> Line<T> {
    fn encode(value: T) -> io::Result<Self> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        Ok(Self { value, bytes })
    }
}

pub(super) struct Log<T> {
    path: PathBuf,
    rows: VecDeque<Line<T>>,
    bytes: usize,
    max_bytes: usize,
    trailing: bool,
}

impl<T> Log<T> {
    fn empty(path: PathBuf, max_bytes: usize) -> Self {
        Self {
            path,
            rows: VecDeque::new(),
            bytes: 0,
            max_bytes,
            trailing: false,
        }
    }

    pub(super) fn rows(&self) -> impl DoubleEndedIterator<Item = &T> + ExactSizeIterator + Clone {
        self.rows.iter().map(|line| &line.value)
    }
}

impl<T: DeserializeOwned> Log<T> {
    pub(super) fn read(path: PathBuf, max_bytes: usize) -> io::Result<Self> {
        let mut log = Self::empty(path, max_bytes);
        let file = match open_private(&log.path, OpenOptions::new().read(true)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(log),
            Err(error) => return Err(error),
        };
        let mut contents = Vec::new();
        file.take((max_bytes + 1) as u64)
            .read_to_end(&mut contents)?;
        if contents.len() > max_bytes {
            return Err(invalid("soak log exceeds its byte limit"));
        }
        for bytes in contents.split_inclusive(|byte| *byte == b'\n') {
            if !bytes.ends_with(b"\n") {
                log.trailing = true;
                break;
            }
            let value = serde_json::from_slice(bytes)?;
            log.rows.push_back(Line {
                value,
                bytes: bytes.to_vec(),
            });
            log.bytes += bytes.len();
        }
        Ok(log)
    }
}

impl<T> Log<T> {
    fn push(&mut self, line: Line<T>, max_rows: usize) -> io::Result<()> {
        if line.bytes.len() > self.max_bytes || max_rows == 0 {
            return Err(invalid("soak log entry is too large"));
        }
        if self.rows.len() >= max_rows || self.bytes + line.bytes.len() > self.max_bytes {
            let mut bytes = self.bytes;
            let mut skip = 0;
            while self.rows.len() - skip >= max_rows || bytes + line.bytes.len() > self.max_bytes {
                bytes -= self.rows[skip].bytes.len();
                skip += 1;
            }
            self.rewrite(self.rows.iter().skip(skip).chain(std::iter::once(&line)))?;
            self.rows.drain(..skip);
            self.bytes = bytes;
        } else {
            let mut file = open_private(&self.path, OpenOptions::new().append(true).create(true))?;
            if self.trailing {
                file.set_len(self.bytes as u64)?;
            }
            file.write_all(&line.bytes)?;
            file.sync_data()?;
            if self.bytes == 0 {
                self.sync_directory()?;
            }
        }
        self.trailing = false;
        self.bytes += line.bytes.len();
        self.rows.push_back(line);
        Ok(())
    }

    fn replace(&mut self, mut rows: VecDeque<Line<T>>) -> io::Result<()> {
        let mut bytes: usize = rows.iter().map(|row| row.bytes.len()).sum();
        while bytes > self.max_bytes {
            let oldest = rows
                .pop_front()
                .ok_or_else(|| invalid("invalid soak log size"))?;
            bytes -= oldest.bytes.len();
        }
        self.rewrite(&rows)?;
        self.bytes = bytes;
        self.trailing = false;
        self.rows = rows;
        Ok(())
    }

    fn rewrite<'a>(&self, rows: impl IntoIterator<Item = &'a Line<T>>) -> io::Result<()>
    where
        T: 'a,
    {
        let dir = self
            .path
            .parent()
            .ok_or_else(|| invalid("missing soak directory"))?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        for row in rows {
            temp.write_all(&row.bytes)?;
        }
        temp.as_file().sync_all()?;
        temp.persist(&self.path).map_err(|error| error.error)?;
        self.sync_directory()
    }

    fn sync_directory(&self) -> io::Result<()> {
        let dir = self
            .path
            .parent()
            .ok_or_else(|| invalid("missing soak directory"))?;
        File::open(dir)?.sync_all()
    }
}

impl<T: Serialize> Log<T> {
    pub(super) fn add(&mut self, row: T, max_rows: usize) -> io::Result<()> {
        self.push(Line::encode(row)?, max_rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seventy_two_hours_of_samples_fit_and_old_points_keep_their_means() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("series.jsonl");
        let mut log = Log::<Point>::empty(path.clone(), SERIES_BYTES);
        let mut rows = VecDeque::new();
        for n in 0..(72 * 120) {
            rows.push_back(
                Line::encode(Point {
                    seq: n + 1,
                    sample: Sample {
                        t_ms: n * 30_000,
                        rss_bytes: Some(n * 2),
                        disk_bytes: (n % 2 == 0).then_some(n),
                        ..Sample::default()
                    },
                    averaged: false,
                })
                .unwrap(),
            );
        }
        log.replace(rows).unwrap();
        log.compact(72 * 60 * 60 * 1000).unwrap();
        let log = Log::<Point>::read(path.clone(), SERIES_BYTES).unwrap();
        assert!(path.metadata().unwrap().len() <= SERIES_BYTES as u64);
        assert!(log.rows().len() < 72 * 120);
        let first = log.rows().next().unwrap();
        assert_eq!(first.seq, 10);
        assert!(first.averaged);
        assert_eq!(first.sample.rss_bytes, Some(9));
        assert_eq!(first.sample.disk_bytes, Some(4));
        let recent = log.rows().next_back().unwrap();
        assert_eq!(recent.seq, 8640);
        assert!(!recent.averaged);
    }

    #[test]
    fn a_full_recent_series_stays_bounded_and_recovers_a_partial_tail() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("series.jsonl");
        let mut log = Log::<Point>::empty(path.clone(), 500);
        for t_ms in 1..20 {
            log.add_sample(Sample {
                t_ms,
                ..Sample::default()
            })
            .unwrap();
            assert!(path.metadata().unwrap().len() <= 500);
        }
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"seq\":").unwrap();
        let mut log = Log::<Point>::read(path, 500).unwrap();
        assert_eq!(log.rows().next_back().unwrap().seq, 19);
        log.add_sample(Sample {
            t_ms: 20,
            ..Sample::default()
        })
        .unwrap();
        let log = Log::<Point>::read(log.path, 500).unwrap();
        assert_eq!(log.rows().next_back().unwrap().seq, 20);
        assert!(log.rows().len() < 20);
    }
}
