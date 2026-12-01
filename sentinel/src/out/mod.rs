//! Publish small, structured views of Sentinel's private state.

mod feed;
mod sanitize;

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{open, openat, renameat, unlinkat, AtFlags, Mode, OFlags};
use rustix::process::geteuid;
use serde::Serialize;
use serde_json::Value;

use crate::config::OutputConfig;
use crate::delta::{Engine, Item, Subject};

const FEED: &str = "feed.json";
const FEED_TEMP: &str = ".feed.json.tmp";
const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub struct Outputs {
    config: OutputConfig,
    errors: u64,
    reported: BTreeSet<(&'static str, String)>,
}

impl Outputs {
    pub fn new(config: OutputConfig) -> Self {
        Self {
            config,
            errors: 0,
            reported: BTreeSet::new(),
        }
    }

    pub fn emit(&mut self, dir: &Path, engine: &Engine, now: u64) {
        let result = (|| {
            let dir = open(dir, DIRECTORY, Mode::empty())?;
            let snapshot = feed::Snapshot::new(engine, now, self.config.bar_top_items, 0);
            atomic_json(&dir, FEED_TEMP, FEED, &snapshot.feed())
        })();
        self.report("write feed", result);
    }

    pub fn errors(&self) -> u64 {
        self.errors
    }

    fn report(&mut self, operation: &'static str, result: io::Result<()>) {
        if let Err(error) = result {
            self.errors = self.errors.saturating_add(1);
            let message = error.to_string();
            if self.reported.insert((operation, message.clone())) {
                let _ = writeln!(
                    io::stderr().lock(),
                    "Sentinel outputs: {operation}: {message}"
                );
            }
        }
    }
}

pub fn read_bar(dir: &Path) -> io::Result<Value> {
    let dir = open(dir, DIRECTORY, Mode::empty())?;
    let file = open_private(&dir, FEED, OFlags::RDONLY)?;
    let mut bytes = Vec::new();
    file.take(512 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 512 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Sentinel feed is too large",
        ));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

struct ItemFields {
    id: String,
    kind: String,
    app: String,
    evidence: Vec<String>,
}

impl ItemFields {
    fn new(item: &Item) -> Self {
        let app = match item.key.subject {
            Subject::App(_) => sanitize::text(&item.sample.label, 64),
            Subject::Host(_) => "host".into(),
        };
        Self {
            id: sanitize::text(&item.id, 128),
            kind: sanitize::text(&item.key.kind, 64),
            app,
            evidence: item
                .sample
                .evidence_ids
                .iter()
                .take(32)
                .map(|id| sanitize::text(id, 96))
                .collect(),
        }
    }
}

fn open_private(dir: impl std::os::fd::AsFd, name: &str, flags: OFlags) -> io::Result<File> {
    let file = File::from(openat(
        dir,
        name,
        flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        PRIVATE_FILE,
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != geteuid().as_raw()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected an owner-only regular file",
        ));
    }
    Ok(file)
}

fn atomic_json(
    dir: impl std::os::fd::AsFd,
    staging: &str,
    name: &str,
    doc: &impl Serialize,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(doc)?;
    bytes.push(b'\n');
    atomic_write(dir, staging, name, &bytes)
}

fn atomic_write(
    dir: impl std::os::fd::AsFd,
    staging: &str,
    name: &str,
    bytes: &[u8],
) -> io::Result<()> {
    match unlinkat(&dir, staging, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    let mut file = open_private(
        &dir,
        staging,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
    )?;
    file.write_all(bytes)?;
    file.sync_all()?;
    renameat(&dir, staging, &dir, name)?;
    rustix::fs::fsync(&dir)?;
    Ok(())
}
