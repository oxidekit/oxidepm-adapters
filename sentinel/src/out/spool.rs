//! Publish sequence-numbered alerts and retain a rolling per-kind rate budget.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;

use rustix::fs::{fsync, unlinkat, AtFlags, Dir, OFlags};
use serde::{Deserialize, Serialize};

use super::{atomic_json, atomic_write, open_private, private_directory, AlertRecord};
use crate::{config::OutputConfig, store::Record};

const DIRECTORY: &str = "alerts";
const PROGRESS: &str = ".spool-progress.json";
const PROGRESS_TEMP: &str = ".spool-progress.tmp";
const MINUTE_MS: u64 = 60_000;

#[derive(Default)]
pub struct Spool {
    identity: Option<(u64, u64)>,
    index: Option<Index>,
}

struct Index {
    files: BTreeSet<u64>,
    progress: Progress,
    saved_through: u64,
}

// Retention can remove files that still count against the current minute. Save their
// timestamps and the consumed ledger position separately, including rate-limited gaps.
#[derive(Default, Deserialize, Serialize)]
struct Progress {
    through: u64,
    at: u64,
    dropped_by_rate: u64,
    recent: BTreeMap<String, VecDeque<u64>>,
}

impl Spool {
    pub fn directory(&mut self, state: &File) -> io::Result<File> {
        let dir = private_directory(state, DIRECTORY)?;
        let metadata = dir.metadata()?;
        let identity = (metadata.dev(), metadata.ino());
        if *self.identity.get_or_insert(identity) != identity {
            return Err(io::Error::other("alert directory was replaced"));
        }
        Ok(dir)
    }

    pub fn dropped_by_rate(&self) -> u64 {
        self.index
            .as_ref()
            .map_or(0, |index| index.progress.dropped_by_rate)
    }

    pub fn emit<'a>(
        &mut self,
        state: &File,
        dir: &File,
        records: impl Iterator<Item = &'a Record>,
        config: OutputConfig,
        now: u64,
    ) -> io::Result<()> {
        if self.index.is_none() {
            self.index = Some(Index::open(state, dir)?);
        }
        let index = self.index.as_mut().expect("open spool index");
        let through = index.progress.through;
        let highest = index.files.last().copied().unwrap_or(0);
        let mut records = records
            .skip_while(|record| record.sequence <= through)
            .peekable();
        if records.peek().is_some() {
            index.progress.advance(now);
        }
        let now = index.progress.at;
        for record in records {
            let kind = super::sanitize::text(&record.alert.item.key.kind, 64);
            let recent = index.progress.recent.entry(kind).or_default();
            if record.sequence <= highest {
                // The files are synced before progress. A crash can leave published
                // files ahead of it. The intervening gaps were rate-limited.
                if index.files.contains(&record.sequence) {
                    recent.push_back(now);
                } else {
                    index.progress.drop_record();
                }
            } else if recent.len() >= config.spool_rate_per_kind_per_min {
                index.progress.drop_record();
            } else {
                let sequence = record.sequence;
                atomic_write(
                    dir,
                    &format!(".tmp-{sequence}"),
                    &filename(sequence),
                    &AlertRecord::new(record).line()?,
                )?;
                index.files.insert(sequence);
                recent.push_back(now);
            }
            index.progress.through = record.sequence;
        }

        if index.saved_through != index.progress.through {
            atomic_json(state, PROGRESS_TEMP, PROGRESS, &index.progress)?;
            index.saved_through = index.progress.through;
        }
        index.prune(dir, config.spool_keep)
    }
}

impl Progress {
    fn advance(&mut self, now: u64) {
        self.at = self.at.max(now);
        self.recent.retain(|_, times| {
            while times
                .front()
                .is_some_and(|at| self.at.saturating_sub(*at) >= MINUTE_MS)
            {
                times.pop_front();
            }
            !times.is_empty()
        });
    }

    fn drop_record(&mut self) {
        self.dropped_by_rate = self.dropped_by_rate.saturating_add(1);
    }
}

impl Index {
    fn open(state: &File, dir: &File) -> io::Result<Self> {
        let progress = match open_private(state, PROGRESS, OFlags::RDONLY) {
            Ok(file) => serde_json::from_reader(file.take(512 * 1024))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Progress::default(),
            Err(error) => return Err(error),
        };
        let mut files = BTreeSet::new();
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let Some(sequence) = entry.file_name().to_str().ok().and_then(sequence) else {
                continue;
            };
            // Validate numbered entries before using them as evidence of publication.
            open_private(dir, &filename(sequence), OFlags::RDONLY)?;
            files.insert(sequence);
        }
        Ok(Self {
            files,
            saved_through: progress.through,
            progress,
        })
    }

    fn prune(&mut self, dir: &File, keep: usize) -> io::Result<()> {
        if self.files.len() <= keep {
            return Ok(());
        }
        while self.files.len() > keep {
            let oldest = *self.files.first().expect("spool exceeds retention");
            match unlinkat(dir, filename(oldest), AtFlags::empty()) {
                Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
            self.files.remove(&oldest);
        }
        fsync(dir)?;
        Ok(())
    }
}

fn filename(sequence: u64) -> String {
    format!("{sequence:020}.json")
}

fn sequence(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(".json")?;
    if digits.len() != 20 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|&sequence| sequence != 0)
}
