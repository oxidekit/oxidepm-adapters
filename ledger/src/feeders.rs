//! Definitions for reading live row progress.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_adapter_sdk::Host;
use rustix::fs::OFlags;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::time::Instant;

use crate::files::{invalid, PrivateDir};
use crate::lock::is_human;
use crate::paging::PAGE_BYTES;
use crate::{check_id, Row, Store};

const DEFINITIONS: &str = "feeders.json";
const MAX_FEEDERS: usize = 32;

pub type Feeders = BTreeMap<String, Feeder>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "kind")]
pub enum Feeder {
    File {
        file: String,
        done: String,
        total: String,
        max_age_secs: u64,
    },
    Status {
        apps: Vec<String>,
        count: StatusCount,
        max_age_secs: u64,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusCount {
    Running,
}

impl Feeder {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::File { .. } => "file",
            Self::Status { .. } => "status",
        }
    }

    fn validate(&self) -> io::Result<()> {
        let max_age_secs = match self {
            Self::File {
                file,
                done,
                total,
                max_age_secs,
            } => {
                if !(1..=64).contains(&file.len())
                    || file.starts_with('.')
                    || !file
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                {
                    return Err(input("a feeder file name must be 1 to 64 ASCII letters, digits, dots, underscores or hyphens, without a leading dot"));
                }
                if !valid_pointer(done) || !valid_pointer(total) {
                    return Err(input("done and total must be JSON pointers"));
                }
                max_age_secs
            }
            Self::Status {
                apps, max_age_secs, ..
            } => {
                if apps.is_empty() || apps.iter().any(|name| name.is_empty()) {
                    return Err(input("a status feeder requires app names"));
                }
                if apps.iter().collect::<BTreeSet<_>>().len() != apps.len() {
                    return Err(input("status feeder app names must be unique"));
                }
                max_age_secs
            }
        };
        if !(10..=86_400).contains(max_age_secs) {
            return Err(input("max_age_secs must be between 10 and 86400"));
        }
        Ok(())
    }
}

fn valid_pointer(pointer: &str) -> bool {
    (pointer.is_empty() || pointer.starts_with('/'))
        && pointer
            .split('~')
            .skip(1)
            .all(|suffix| suffix.starts_with(['0', '1']))
}

impl Store {
    pub fn feeders(&self) -> io::Result<Feeders> {
        definitions_at(&self.dir)
    }

    pub fn change_feeder(
        &self,
        id: &str,
        spec: Option<Feeder>,
        dry_run: bool,
        actor: &ActorView,
    ) -> io::Result<()> {
        if !is_human(Some(actor)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "only a human actor may change a feeder",
            ));
        }
        check_id(id)?;
        if let Some(spec) = &spec {
            spec.validate()?;
        }
        let lock = self.lock(spec.is_some() && !dry_run, !dry_run)?;
        let dir = lock
            .as_ref()
            .map(|_| PrivateDir::open(&self.dir))
            .transpose()?;
        let mut feeders = dir
            .as_ref()
            .map_or_else(|| Ok(Feeders::new()), read_definitions)?;
        if let Some(spec) = spec {
            if feeders.len() >= MAX_FEEDERS && !feeders.contains_key(id) {
                return Err(input("a ledger can have at most 32 feeders"));
            }
            feeders.insert(id.into(), spec);
        } else if feeders.remove(id).is_none() {
            return Err(input("unknown feeder"));
        }
        let bytes = serde_json::to_vec(&feeders)?;
        if bytes.len() > PAGE_BYTES {
            return Err(input("feeder definitions exceed 192 KiB"));
        }
        if !dry_run {
            dir.expect("live feeder changes hold a ledger lock")
                .write_atomic(DEFINITIONS, &bytes)?;
        }
        Ok(())
    }
}

fn definitions_at(path: &Path) -> io::Result<Feeders> {
    match PrivateDir::open(path) {
        Ok(dir) => read_definitions(&dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Feeders::new()),
        Err(error) => Err(error),
    }
}

fn read_definitions(dir: &PrivateDir) -> io::Result<Feeders> {
    let Some(file) = dir.file(DEFINITIONS, OFlags::RDONLY)? else {
        return Ok(Feeders::new());
    };
    let mut bytes = Vec::new();
    file.take(PAGE_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > PAGE_BYTES {
        return Err(invalid("feeder definitions exceed 192 KiB"));
    }
    let feeders: Feeders =
        serde_json::from_slice(&bytes).map_err(|_| invalid("invalid feeder definitions"))?;
    if feeders.len() > MAX_FEEDERS {
        return Err(invalid("a ledger can have at most 32 feeders"));
    }
    for (id, spec) in &feeders {
        check_id(id)?;
        spec.validate()?;
    }
    Ok(feeders)
}

fn input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

const MAX_REFRESH: usize = 16;
const REFRESH_BUDGET: Duration = Duration::from_secs(5);
const MAX_FEED_BYTES: u64 = 64 * 1024;
const MAX_TOTAL: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Live {
    #[serde(flatten)]
    pub value: LiveValue,
    pub at: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveValue {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    done: Option<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    total: Option<u64>,
    stale: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    reason: Option<StaleReason>,
}

impl LiveValue {
    pub(crate) fn counts_within_bounds(self) -> bool {
        [self.done, self.total]
            .into_iter()
            .flatten()
            .all(|count| count <= MAX_TOTAL)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StaleReason {
    Missing,
    Unreadable,
    TooOld,
    BadShape,
    UnknownFeeder,
    HostRefused,
    AppMissing,
}

impl StaleReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Unreadable => "unreadable",
            Self::TooOld => "too_old",
            Self::BadShape => "bad_shape",
            Self::UnknownFeeder => "unknown_feeder",
            Self::HostRefused => "host_refused",
            Self::AppMissing => "app_missing",
        }
    }
}

impl Live {
    pub fn fresh(done: u64, total: u64, at: u64) -> Self {
        Self::new(Some((done, total)), at, None)
    }

    fn failed(at: u64, reason: StaleReason) -> Self {
        Self::new(None, at, Some(reason))
    }

    fn new(counts: Option<(u64, u64)>, at: u64, reason: Option<StaleReason>) -> Self {
        Self {
            value: LiveValue {
                done: counts.map(|(done, _)| done),
                total: counts.map(|(_, total)| total),
                stale: reason.is_some(),
                reason,
            },
            at,
        }
    }
}

impl std::fmt::Display for LiveValue {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let (Some(done), Some(total)) = (self.done, self.total) {
            write!(out, "live {done}/{total}")?;
            if let Some(reason) = self.reason {
                write!(out, " [stale: {}]", reason.as_str())?;
            }
        } else if let Some(reason) = self.reason {
            write!(out, "live stale ({})", reason.as_str())?;
        }
        Ok(())
    }
}

/// Refresh distinct feeders in page order. Rows sharing an ID share the same reading.
pub async fn refresh<'a>(
    state: &Path,
    store: &Store,
    host: &Host,
    rows: impl IntoIterator<Item = &'a Row>,
    now: u64,
) -> BTreeMap<&'a str, Live> {
    let rows: Vec<_> = rows
        .into_iter()
        .filter_map(|row| Some((row.id.as_str(), row.feeder.as_deref()?)))
        .collect();
    if rows.is_empty() {
        return BTreeMap::new();
    }
    let deadline = Instant::now() + REFRESH_BUDGET;
    let dir = store.dir.clone();
    let Some(Ok(feeders)) = read_before(deadline, move || definitions_at(&dir)).await else {
        return rows
            .into_iter()
            .map(|(row, _)| (row, Live::failed(now, StaleReason::Unreadable)))
            .collect();
    };

    let mut selected = BTreeMap::new();
    for &(_, id) in &rows {
        if selected.len() == MAX_REFRESH {
            break;
        }
        if let Some(spec) = feeders.get(id) {
            selected.insert(id, spec);
        }
    }

    let files = async {
        let mut readings = BTreeMap::new();
        for (&id, &spec) in &selected {
            if let Feeder::File { .. } = spec {
                let state = state.to_owned();
                let spec = spec.clone();
                let reading = read_before(deadline, move || file_live(&state, &spec, now))
                    .await
                    .unwrap_or_else(|| Live::failed(now, StaleReason::Unreadable));
                readings.insert(id, reading);
            }
        }
        readings
    };
    let status = async {
        if selected
            .values()
            .any(|spec| matches!(spec, Feeder::Status { .. }))
        {
            Some(StatusSnapshot::request(host, deadline).await)
        } else {
            None
        }
    };
    let (mut readings, status) = tokio::join!(files, status);
    if let Some(status) = status {
        for (id, spec) in selected {
            if let Feeder::Status {
                apps,
                count: StatusCount::Running,
                ..
            } = spec
            {
                readings.insert(
                    id,
                    match &status {
                        Ok(snapshot) => snapshot.count_running(apps),
                        Err(reason) => Live::failed(now, *reason),
                    },
                );
            }
        }
    }

    rows.into_iter()
        .filter_map(|(row, id)| {
            let live = if feeders.contains_key(id) {
                *readings.get(id)?
            } else {
                Live::failed(now, StaleReason::UnknownFeeder)
            };
            Some((row, live))
        })
        .collect()
}

// Regular-file I/O can block in the filesystem. Bound the time the caller waits,
// and cancel work that has not started when the budget expires.
async fn read_before<T: Send + 'static>(
    deadline: Instant,
    read: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    if Instant::now() >= deadline {
        return None;
    }
    let task = tokio::task::spawn_blocking(read);
    let cancel = task.abort_handle();
    match tokio::time::timeout_at(deadline, task).await {
        Ok(result) => result.ok(),
        Err(_) => {
            cancel.abort();
            None
        }
    }
}

fn file_live(state: &Path, spec: &Feeder, now: u64) -> Live {
    let Feeder::File {
        file,
        done,
        total,
        max_age_secs,
    } = spec
    else {
        unreachable!("file feeder only");
    };
    read_file(state, file, done, total, *max_age_secs, now)
        .unwrap_or_else(|reason| Live::failed(now, reason))
}

fn read_file(
    state: &Path,
    name: &str,
    done: &str,
    total: &str,
    max_age_secs: u64,
    now: u64,
) -> Result<Live, StaleReason> {
    use StaleReason::{BadShape, Missing, TooOld, Unreadable};

    let dir = PrivateDir::open(state)
        .and_then(|state| state.child("feeds", false))
        .map_err(|_| Unreadable)?
        .ok_or(Missing)?;
    let (file, at) = open_feed(&dir, name)?;
    if now.saturating_sub(at) > max_age_secs * 1000 {
        return Err(TooOld);
    }

    let value: serde_json::Value = read_feed(file)?;
    let done = value
        .pointer(done)
        .and_then(serde_json::Value::as_u64)
        .ok_or(BadShape)?;
    let total = value
        .pointer(total)
        .and_then(serde_json::Value::as_u64)
        .ok_or(BadShape)?;
    if done > total || total > MAX_TOTAL {
        return Err(BadShape);
    }
    Ok(Live::fresh(done, total, at))
}

pub(crate) fn open_feed(dir: &PrivateDir, name: &str) -> Result<(File, u64), StaleReason> {
    use StaleReason::{BadShape, Missing, Unreadable};

    let file = dir
        .file(name, OFlags::RDONLY)
        .map_err(|_| Unreadable)?
        .ok_or(Missing)?;
    let metadata = file.metadata().map_err(|_| Unreadable)?;
    // SAFETY: geteuid always returns the process's effective user ID.
    let uid = unsafe { libc::geteuid() };
    if metadata.uid() != uid || metadata.mode() & (0o7777 & !0o600) != 0 {
        return Err(Unreadable);
    }
    if metadata.len() > MAX_FEED_BYTES {
        return Err(BadShape);
    }
    let modified = metadata.modified().map_err(|_| Unreadable)?;
    let at = modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    Ok((file, at))
}

pub(crate) fn read_feed<T: DeserializeOwned>(file: File) -> Result<T, StaleReason> {
    use StaleReason::{BadShape, Unreadable};

    let mut bytes = Vec::new();
    file.take(MAX_FEED_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Unreadable)?;
    if bytes.len() as u64 > MAX_FEED_BYTES {
        return Err(BadShape);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| BadShape)?;
    serde_json::from_str(text).map_err(|_| BadShape)
}

struct StatusSnapshot {
    running: BTreeMap<String, bool>,
    at: u64,
}

impl StatusSnapshot {
    async fn request(host: &Host, deadline: Instant) -> Result<Self, StaleReason> {
        use StaleReason::{BadShape, HostRefused};

        #[derive(Deserialize)]
        struct Body {
            apps: Vec<App>,
        }

        #[derive(Deserialize)]
        struct App {
            name: String,
            state: String,
        }

        if Instant::now() >= deadline {
            return Err(HostRefused);
        }
        let response = tokio::time::timeout_at(
            deadline,
            host.request(serde_json::json!({"type": "status_snapshot"})),
        )
        .await
        .map_err(|_| HostRefused)?
        .map_err(|_| HostRefused)?;
        let at = crate::stale::now_ms();
        match response["type"].as_str() {
            Some("status_snapshot") => {}
            Some("error") => return Err(HostRefused),
            _ => return Err(BadShape),
        }
        let body: Body = serde_json::from_value(response).map_err(|_| BadShape)?;
        let running = body
            .apps
            .into_iter()
            .map(|app| (app.name, app.state == "running"))
            .collect();
        Ok(Self { running, at })
    }

    fn count_running(&self, apps: &[String]) -> Live {
        let mut done = 0;
        let mut reason = None;
        for name in apps {
            match self.running.get(name) {
                Some(running) => done += u64::from(*running),
                None => reason = Some(StaleReason::AppMissing),
            }
        }
        Live::new(Some((done, apps.len() as u64)), self.at, reason)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, FileTimes, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::time::Duration;

    use super::*;

    #[test]
    fn checks_file_age_against_the_call_clock() {
        let state = tempfile::tempdir().unwrap();
        fs::set_permissions(state.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let feeds = state.path().join("feeds");
        fs::create_dir(&feeds).unwrap();
        fs::set_permissions(&feeds, fs::Permissions::from_mode(0o700)).unwrap();
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(feeds.join("build.json"))
            .unwrap();
        file.write_all(br#"{"jobs":[{"done":2,"~total/":3}]}"#)
            .unwrap();
        let at = 1_000_000;
        file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(at)))
            .unwrap();
        let read = |now| {
            read_file(
                state.path(),
                "build.json",
                "/jobs/0/done",
                "/jobs/0/~0total~1",
                10,
                now,
            )
        };
        let fresh = read(at + 10_000).unwrap();
        assert_eq!(fresh.at, at);
        assert_eq!(fresh.value.done, Some(2));
        assert_eq!(fresh.value.total, Some(3));
        assert_eq!(read(at + 10_001).unwrap_err(), StaleReason::TooOld);
    }
}
