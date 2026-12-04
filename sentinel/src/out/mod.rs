//! Publish small, structured views of Sentinel's private state.

mod feed;
mod inbox;
mod sanitize;
mod spool;

pub use sanitize::text as sanitize_text;

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{mkdirat, open, openat, renameat, unlinkat, AtFlags, Mode, OFlags};
use rustix::process::geteuid;
use serde::Serialize;
use serde_json::Value;

use crate::config::OutputConfig;
use crate::delta::{Engine, Item, Severity, Subject, Transition};
use crate::explain_attach::Explanations;
use crate::store::Record;

const FEED: &str = "feed.json";
const FEED_TEMP: &str = ".feed.json.tmp";
const MAX_ALERT_BYTES: usize = 2 * 1024;
const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub struct Outputs {
    config: OutputConfig,
    spool: spool::Spool,
    inbox_through: u64,
    errors: u64,
    reported: BTreeSet<(&'static str, String)>,
}

impl Outputs {
    pub fn new(config: OutputConfig, inbox_through: u64) -> Self {
        Self {
            config,
            spool: spool::Spool::default(),
            inbox_through,
            errors: 0,
            reported: BTreeSet::new(),
        }
    }

    pub(crate) fn emit<'a>(
        &mut self,
        dir: &Path,
        records: impl Iterator<Item = &'a Record> + Clone,
        engine: &Engine,
        explanations: &Explanations,
        now: u64,
    ) {
        let dir = match open(dir, DIRECTORY, Mode::empty()) {
            Ok(dir) => File::from(dir),
            Err(error) => {
                self.report("open state directory", Err(error.into()));
                return;
            }
        };
        let spool = match self.spool.directory(&dir) {
            Ok(spool) => Some(spool),
            Err(error) => {
                self.report("open alert directory", Err(error));
                None
            }
        };
        if let Some(spool) = &spool {
            let result = self
                .spool
                .emit(&dir, spool, records.clone(), self.config, now);
            self.report("publish alerts", result);
        }

        let snapshot = self.snapshot(engine, explanations, now);
        self.write_feed(&dir, &snapshot);
        if let Some(spool) = &spool {
            self.report(
                "write alert snapshot",
                atomic_json(spool, ".snapshot.json.tmp", "snapshot.json", &snapshot),
            );
        }

        let through = self.inbox_through;
        let mut new = records
            .skip_while(|record| record.sequence <= through)
            .peekable();
        if new.peek().is_some() {
            match inbox::directory(&dir) {
                Ok(inbox) => {
                    for record in new {
                        self.report("append inbox", inbox::append(&inbox, record));
                        self.inbox_through = record.sequence;
                    }
                }
                Err(error) => {
                    self.report("open inbox directory", Err(error));
                    self.inbox_through = new.last().expect("new inbox records").sequence;
                }
            }
        }
    }

    pub(crate) fn refresh_feed(
        &mut self,
        dir: &Path,
        engine: &Engine,
        explanations: &Explanations,
        now: u64,
    ) {
        match open(dir, DIRECTORY, Mode::empty()) {
            Ok(dir) => {
                let snapshot = self.snapshot(engine, explanations, now);
                self.write_feed(&File::from(dir), &snapshot);
            }
            Err(error) => self.report("open state directory", Err(error.into())),
        }
    }

    fn snapshot<'a>(
        &self,
        engine: &Engine,
        explanations: &'a Explanations,
        now: u64,
    ) -> feed::Snapshot<Vec<feed::Entry<'a>>> {
        feed::Snapshot::new(
            engine,
            explanations,
            now,
            self.config.bar_top_items,
            self.dropped_by_rate(),
        )
    }

    fn write_feed(&mut self, dir: &File, snapshot: &feed::Snapshot<Vec<feed::Entry<'_>>>) {
        self.report(
            "write feed",
            atomic_json(dir, FEED_TEMP, FEED, &snapshot.feed()),
        );
    }

    pub fn dropped_by_rate(&self) -> u64 {
        self.spool.dropped_by_rate()
    }

    pub fn errors(&self) -> u64 {
        self.errors
    }

    pub(crate) fn report(&mut self, operation: &'static str, result: io::Result<()>) {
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

#[derive(Serialize)]
struct ItemFields {
    #[serde(rename = "item")]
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

#[derive(Serialize)]
struct AlertRecord {
    schema: u8,
    delivery_id: String,
    transition: Transition,
    #[serde(flatten)]
    fields: ItemFields,
    severity: Severity,
    reading: Option<u64>,
    at: u64,
}

impl AlertRecord {
    fn new(record: &Record) -> Self {
        let item = &record.alert.item;
        Self {
            schema: 1,
            delivery_id: record.sequence.to_string(),
            transition: record.alert.transition,
            fields: ItemFields::new(item),
            severity: item.sample.severity,
            reading: item.sample.value.numeric(),
            at: record.at,
        }
    }

    fn line(mut self) -> io::Result<Vec<u8>> {
        loop {
            let mut bytes = serde_json::to_vec(&self)?;
            if bytes.len() < MAX_ALERT_BYTES {
                bytes.push(b'\n');
                return Ok(bytes);
            }
            if self.fields.evidence.pop().is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "alert exceeds its size limit",
                ));
            }
        }
    }
}

pub(crate) fn private_directory(parent: &File, name: &str) -> io::Result<File> {
    const MODE: Mode = Mode::RWXU;
    match mkdirat(parent, name, MODE) {
        Ok(()) => rustix::fs::fsync(parent)?,
        Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let dir = File::from(openat(parent, name, DIRECTORY, Mode::empty())?);
    let metadata = dir.metadata()?;
    if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected an owner-only directory with mode 0700",
        ));
    }
    Ok(dir)
}

pub fn open_private(dir: impl std::os::fd::AsFd, name: &str, flags: OFlags) -> io::Result<File> {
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

pub(crate) fn atomic_json(
    dir: impl std::os::fd::AsFd,
    staging: &str,
    name: &str,
    doc: &impl Serialize,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(doc)?;
    bytes.push(b'\n');
    atomic_write(dir, staging, name, &bytes)
}

pub fn atomic_write(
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
