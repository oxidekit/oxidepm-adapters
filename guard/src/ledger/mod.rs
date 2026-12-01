//! Disk ledger: how many bytes each lane's directories use.
//!
//! The ledger walks lane roots a slice at a time, never writes to them and keeps its figures in
//! `ledger.json` in the state directory. Roots must be listed in the installed read grant; a
//! root the sandbox denies is reported as unreachable.

pub mod btrfs_du;
pub mod cache;
pub mod protect;
pub mod scan;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::Serialize;

use crate::config::LedgerConfig;
use cache::{Cache, CachedLane, Figure};
use protect::Protection;
use scan::{Budget, LaneScan, Step};

struct Lane {
    roots: Vec<PathBuf>,
    scan: Option<LaneScan>,
    figure: Option<Figure>,
    rescan_required: bool,
    due: Instant,
}

/// What one tick did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tick {
    pub lane: Option<String>,
    pub ops: u32,
    pub finished: bool,
}

/// The ledger as reported to callers.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Report {
    pub lanes: BTreeMap<String, LaneReport>,
    pub priority_lowered: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LaneReport {
    pub roots: Vec<PathBuf>,
    pub scanning: bool,
    pub figure: Option<Figure>,
}

pub struct Ledger {
    dir: PathBuf,
    lanes: BTreeMap<String, Lane>,
    order: Vec<String>,
    cursor: usize,
    budget: Budget,
    rescan: Duration,
    cache: Cache,
    protection: Arc<Protection>,
}

impl Ledger {
    /// Create the ledger for the configured lanes, reusing cached figures whose roots match.
    pub fn open(dir: &Path, config: &LedgerConfig, now: Instant) -> Self {
        Self::open_with_protection(dir, config, Arc::default(), now)
    }

    pub fn open_with_protection(
        dir: &Path,
        config: &LedgerConfig,
        protection: Arc<Protection>,
        now: Instant,
    ) -> Self {
        let mut cache = Cache::load(dir);
        cache.lanes.retain(|name, cached| {
            config
                .lanes
                .get(name)
                .is_some_and(|lane| lane.roots == cached.roots)
        });
        let same_protection = cache.protection.as_ref() == Some(protection.as_ref());
        let rescan = Duration::from_secs(u64::from(config.rescan_interval_seconds));
        let mut lanes = BTreeMap::new();
        for (name, lane) in &config.lanes {
            let figure = cache.lanes.get(name).map(|cached| cached.figure.clone());
            let due = match &figure {
                Some(figure) if same_protection => {
                    let age = (Utc::now() - figure.scanned_at)
                        .to_std()
                        .unwrap_or(Duration::ZERO);
                    now + rescan.saturating_sub(age)
                }
                _ => now,
            };
            lanes.insert(
                name.clone(),
                Lane {
                    roots: lane.roots.clone(),
                    scan: None,
                    figure,
                    rescan_required: !same_protection && cache.lanes.contains_key(name),
                    due,
                },
            );
        }
        if !same_protection {
            cache.lanes.clear();
        }
        cache.protection = Some(protection.as_ref().clone());
        Self {
            dir: dir.to_owned(),
            order: lanes.keys().cloned().collect(),
            lanes,
            cursor: 0,
            budget: Budget {
                max_ops: config.max_entries_per_tick,
                max_time: Duration::from_millis(u64::from(config.max_millis_per_tick)),
            },
            rescan,
            cache,
            protection,
        }
    }

    /// Advance the next lane that has a pass running or is due, by one budget of work.
    pub fn tick(&mut self, now: Instant) -> Tick {
        let count = self.order.len();
        for offset in 0..count {
            let index = (self.cursor + offset) % count;
            let name = self.order[index].clone();
            let lane = self.lanes.get_mut(&name).expect("lane exists");
            if lane.scan.is_none() {
                if now < lane.due {
                    continue;
                }
                lane.scan = Some(LaneScan::with_protection(
                    &lane.roots,
                    self.protection.clone(),
                ));
            }
            self.cursor = index + 1;
            let step = lane.scan.as_mut().expect("scan started").step(self.budget);
            return match step {
                Step::More { ops } => Tick {
                    lane: Some(name),
                    ops,
                    finished: false,
                },
                Step::Done { ops, figure } => {
                    lane.scan = None;
                    lane.rescan_required = false;
                    lane.due = now + self.rescan;
                    lane.figure = Some((*figure).clone());
                    self.cache.lanes.insert(
                        name.clone(),
                        CachedLane {
                            roots: lane.roots.clone(),
                            figure: *figure,
                        },
                    );
                    if let Err(error) = self.cache.save(&self.dir) {
                        eprintln!("guard: could not save ledger.json: {error}");
                    }
                    Tick {
                        lane: Some(name),
                        ops,
                        finished: true,
                    }
                }
            };
        }
        Tick::default()
    }

    pub fn report(&self) -> Report {
        Report {
            lanes: self
                .lanes
                .iter()
                .map(|(name, lane)| {
                    (
                        name.clone(),
                        LaneReport {
                            roots: lane.roots.clone(),
                            scanning: lane.scan.is_some() || lane.rescan_required,
                            figure: lane.figure.clone(),
                        },
                    )
                })
                .collect(),
            priority_lowered: false,
        }
    }
}

/// Lower the calling thread's CPU and disk priority. Returns whether both calls succeeded.
pub fn lower_thread_priority() -> bool {
    // SAFETY: both calls take plain integers and affect only the calling thread.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        let cpu = libc::setpriority(libc::PRIO_PROCESS, tid, 19) == 0;
        // IOPRIO_WHO_PROCESS = 1, class idle = 3 in the top bits.
        let io = libc::syscall(libc::SYS_ioprio_set, 1, tid as libc::c_long, 3 << 13) == 0;
        cpu && io
    }
}

/// Run the ledger on the calling thread until `stop` is closed. Sleeps `period` between ticks
/// and publishes the report after each tick that changed something.
pub fn run(mut ledger: Ledger, period: Duration, stop: Receiver<()>, publish: impl Fn(Report)) {
    let lowered = lower_thread_priority();
    let announce = |ledger: &Ledger| {
        let mut report = ledger.report();
        report.priority_lowered = lowered;
        publish(report);
    };
    announce(&ledger);
    loop {
        let tick = ledger.tick(Instant::now());
        if tick.finished || tick.lane.is_some() {
            announce(&ledger);
        }
        match stop.recv_timeout(period) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return,
        }
    }
}

/// A sender whose drop ends a running ledger thread.
pub type StopHandle = Sender<()>;
