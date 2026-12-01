//! Recent disk and lane observations and growth estimates.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io;
use std::path::Path;

use oxidepm_core::fsutil::write_atomic;
use serde::{Deserialize, Serialize};

use crate::config::ForecastConfig;

const FILE_NAME: &str = "series.json";
const SCHEMA_VERSION: u32 = 1;
const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
const SAVE_EVERY: usize = 10;
const TOP_GROWERS: usize = 3;
const GIB: f64 = (1_u64 << 30) as f64;

type Ring = VecDeque<(i64, u64)>;

#[derive(Clone, Copy)]
pub struct DiskFloors {
    pub soft_bytes: u64,
    pub hard_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Forecast {
    pub mount: String,
    pub free_bytes: u64,
    /// The warning threshold for this mount.
    pub floor_bytes: u64,
    pub hours_to_floor: Option<f64>,
    pub hard_floor_bytes: u64,
    pub hours_to_hard_floor: Option<f64>,
    pub top_growers: Vec<Grower>,
    pub line: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Grower {
    pub lane: String,
    pub bytes_per_hour: f64,
}

#[derive(Serialize, Deserialize)]
struct History {
    schema_version: u32,
    mounts: BTreeMap<String, Ring>,
    lanes: BTreeMap<String, Ring>,
}

pub struct Series {
    config: ForecastConfig,
    history: History,
    pending: usize,
}

impl Series {
    pub fn new(config: ForecastConfig) -> Self {
        Self {
            config,
            history: History {
                schema_version: SCHEMA_VERSION,
                mounts: BTreeMap::new(),
                lanes: BTreeMap::new(),
            },
            pending: 0,
        }
    }

    pub fn load(dir: &Path, config: ForecastConfig, now: i64) -> Self {
        let mut series = Self::new(config);
        if let Some(history) = fs::read(dir.join(FILE_NAME))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<History>(&bytes).ok())
            .filter(|history| {
                history.schema_version == SCHEMA_VERSION
                    && history
                        .mounts
                        .values()
                        .chain(history.lanes.values())
                        .all(|ring| ring.iter().zip(ring.iter().skip(1)).all(|(a, b)| a.0 < b.0))
            })
        {
            series.history = history;
            if series.prune(now) {
                series.pending = 1;
            }
        }
        series
    }

    pub fn record_mount(&mut self, mount: &str, now: i64, free_bytes: u64) {
        self.pending += usize::from(record(
            self.history.mounts.entry(mount.to_owned()).or_default(),
            now,
            free_bytes,
            i64::from(self.config.interval_seconds),
            i64::from(self.config.retain_days) * DAY,
        ));
    }

    pub fn record_lane(&mut self, lane: &str, now: i64, allocated_bytes: u64) {
        self.pending += usize::from(record(
            self.history.lanes.entry(lane.to_owned()).or_default(),
            now,
            allocated_bytes,
            1,
            i64::from(self.config.retain_days) * DAY,
        ));
    }

    pub fn save_if_due(&mut self, dir: &Path, now: i64) -> io::Result<()> {
        if self.pending >= SAVE_EVERY {
            self.flush(dir, now)?;
        }
        Ok(())
    }

    pub fn flush(&mut self, dir: &Path, now: i64) -> io::Result<()> {
        if self.prune(now) {
            self.pending = self.pending.max(1);
        }
        if self.pending > 0 {
            let bytes = serde_json::to_vec(&self.history)?;
            write_atomic(&dir.join(FILE_NAME), &bytes, false)?;
            self.pending = 0;
        }
        Ok(())
    }

    fn prune(&mut self, now: i64) -> bool {
        let start = now.saturating_sub(i64::from(self.config.retain_days) * DAY);
        let mut changed = false;
        for series in [&mut self.history.mounts, &mut self.history.lanes] {
            series.retain(|_, ring| {
                let len = ring.len();
                let (first, end) = window(ring, start, now);
                ring.truncate(end);
                ring.drain(..first);
                changed |= len != ring.len();
                !ring.is_empty()
            });
        }
        changed
    }

    pub fn forecast<'a>(
        &self,
        mount: &str,
        now: i64,
        free_bytes: u64,
        floors: DiskFloors,
        lanes: impl IntoIterator<Item = &'a str>,
    ) -> Forecast {
        let horizon = i64::from(self.config.window_hours) * HOUR;
        let start = now.saturating_sub(horizon);
        let max_gap = 2 * i64::from(self.config.interval_seconds);
        let slope = self
            .history
            .mounts
            .get(mount)
            .and_then(|ring| hourly_slope(ring, now, horizon, max_gap));
        let hours = |floor: u64| {
            slope
                .filter(|slope| *slope < 0.0)
                .map(|slope| free_bytes.saturating_sub(floor) as f64 / -slope)
        };
        let hours_to_floor = hours(floors.soft_bytes);
        let hours_to_hard_floor = hours(floors.hard_bytes);
        let mut growers: Vec<_> = lanes
            .into_iter()
            .filter_map(|lane| {
                let ring = self.history.lanes.get(lane)?;
                let (first, end) = window(ring, start, now);
                if end - first < 2 {
                    return None;
                }
                let (first_at, first_bytes) = ring[first];
                let (last_at, last_bytes) = ring[end - 1];
                let gained = last_bytes
                    .checked_sub(first_bytes)
                    .filter(|gain| *gain > 0)?;
                Some((
                    gained,
                    lane,
                    gained as f64 * HOUR as f64 / (last_at - first_at) as f64,
                ))
            })
            .collect();
        growers.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        let top_growers: Vec<_> = growers
            .into_iter()
            .take(TOP_GROWERS)
            .map(|(_, lane, bytes_per_hour)| Grower {
                lane: lane.to_owned(),
                bytes_per_hour,
            })
            .collect();
        let estimate = match (hours_to_floor, hours_to_hard_floor) {
            (Some(soft), Some(hard)) => {
                format!("mount {mount} hits soft floor in {soft:.1} h, hard floor in {hard:.1} h")
            }
            _ => format!("mount {mount}: no shrinking-space forecast"),
        };
        let descriptions: Vec<_> = top_growers
            .iter()
            .map(|grower| format!("{} +{:.1} GiB/h", grower.lane, grower.bytes_per_hour / GIB))
            .collect();
        let line = if descriptions.is_empty() {
            estimate
        } else {
            format!("{estimate}; top growers: {}", descriptions.join(", "))
        };
        Forecast {
            mount: mount.to_owned(),
            free_bytes,
            floor_bytes: floors.soft_bytes,
            hours_to_floor,
            hard_floor_bytes: floors.hard_bytes,
            hours_to_hard_floor,
            top_growers,
            line,
        }
    }
}

fn record(ring: &mut Ring, now: i64, bytes: u64, interval: i64, retain: i64) -> bool {
    if ring
        .back()
        .is_some_and(|(last, _)| now.saturating_sub(*last) < interval)
    {
        return false;
    }
    let first = ring.partition_point(|(at, _)| *at < now.saturating_sub(retain));
    ring.drain(..first);
    ring.push_back((now, bytes));
    true
}

fn window(ring: &Ring, start: i64, now: i64) -> (usize, usize) {
    (
        ring.partition_point(|(at, _)| *at < start),
        ring.partition_point(|(at, _)| *at <= now),
    )
}

fn hourly_slope(ring: &Ring, now: i64, horizon: i64, max_gap: i64) -> Option<f64> {
    let end = ring.partition_point(|(at, _)| *at <= now);
    let &(latest, _) = ring.get(end.checked_sub(1)?)?;
    if now.saturating_sub(latest) > max_gap {
        return None;
    }
    // End each one-hour window at an observation. The latest window stays available
    // between samples, even if the configured horizon is exactly an hour.
    let start = latest.saturating_sub(horizon);
    let first = ring.partition_point(|(at, _)| *at < start.saturating_add(HOUR));
    let mut left = ring
        .partition_point(|(at, _)| *at <= start)
        .saturating_sub(1);
    let mut slopes = Vec::new();
    for &(at, bytes) in ring.range(first.min(end)..end) {
        let target = at.saturating_sub(HOUR);
        while left + 1 < end && ring[left + 1].0 <= target {
            left += 1;
        }
        let (before_at, before_bytes) = ring[left];
        if target < before_at {
            continue;
        }
        let mut slope = delta_bytes(bytes, before_bytes);
        if target > before_at {
            let (after_at, after_bytes) = ring[left + 1];
            let gap = after_at.saturating_sub(before_at);
            if gap > max_gap {
                continue;
            }
            // Interpolate the start without spanning a prolonged gap in sampling.
            let fraction = (target - before_at) as f64 / gap as f64;
            slope -= fraction * delta_bytes(after_bytes, before_bytes);
        }
        slopes.push(slope);
    }
    if slopes.is_empty() {
        return None;
    }
    let even = slopes.len().is_multiple_of(2);
    let middle = slopes.len() / 2;
    let (lower, median, _) = slopes.select_nth_unstable_by(middle, f64::total_cmp);
    if even {
        let lower_middle = lower.iter().copied().max_by(f64::total_cmp)?;
        Some((lower_middle + *median) / 2.0)
    } else {
        Some(*median)
    }
}

fn delta_bytes(a: u64, b: u64) -> f64 {
    (i128::from(a) - i128::from(b)) as f64
}
