//! The live sampler reads daemon status and can time one local command.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use oxidepm_adapter_sdk::Host;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::runtime::Handle;

use super::disk::Disk;
use super::Watch;
use crate::caps::{Caps, Ended};
use crate::exec::{self, Env};
use crate::files::{invalid, private_dir};
use crate::record::now_ms;
use crate::verbs::usage;

const DISK_PERIOD_MS: u64 = 60_000;
const HOST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(super) struct Sample {
    pub(super) t_ms: u64,
    pub(super) rss_bytes: Option<u64>,
    pub(super) fds: Option<u64>,
    pub(super) disk_bytes: Option<u64>,
    pub(super) probe_ms: Option<u64>,
    pub(super) gone: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(super) disk_sampled: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

pub(super) trait Source {
    fn sample(&mut self) -> io::Result<Sample>;
}

pub(super) struct SnapshotSource<'a> {
    host: &'a Host,
    app: &'a str,
    cwd: PathBuf,
    disk: Option<Disk>,
    disk_at: Option<u64>,
    probe: Option<Probe>,
    deadline: Instant,
}

impl<'a> SnapshotSource<'a> {
    pub(super) fn new(
        host: &'a Host,
        watch: &Watch<'a>,
        cwd: &Path,
        state: &Path,
        deadline: Instant,
        disk_at: Option<u64>,
    ) -> io::Result<Self> {
        if !cwd.is_absolute() || cwd.starts_with("/proc") || !cwd.is_dir() {
            return Err(usage("the working directory is not an absolute directory"));
        }
        let cwd = cwd.canonicalize()?;
        let disk = watch
            .disk_dir
            .map(|dir| Disk::new(dir, &cwd, state))
            .transpose()?;
        let probe = Probe::new(watch, &cwd, state)?;
        Ok(Self {
            host,
            app: watch.app,
            cwd,
            disk,
            disk_at,
            probe,
            deadline,
        })
    }
}

fn status(reply: &Value, name: &str) -> io::Result<(bool, Option<u64>)> {
    let apps = reply
        .get("apps")
        .and_then(Value::as_array)
        .filter(|_| reply["type"] == "status_snapshot")
        .ok_or_else(|| invalid("the daemon did not return a status snapshot"))?;
    let Some(row) = apps.iter().find(|row| row["name"] == name) else {
        return Ok((true, None));
    };
    if row["pid"].as_u64().is_none_or(|pid| pid == 0) {
        return Ok((true, None));
    }
    let rss = row["tree"]["memory_bytes"]
        .as_u64()
        .filter(|_| row["tree"]["process_count"].as_u64().is_some_and(|n| n > 0));
    Ok((false, rss))
}

impl Source for SnapshotSource<'_> {
    fn sample(&mut self) -> io::Result<Sample> {
        let t_ms = now_ms();
        let result = Handle::current()
            .block_on(async {
                tokio::time::timeout(
                    HOST_TIMEOUT,
                    self.host.request(json!({"type": "status_snapshot"})),
                )
                .await
            })
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "status snapshot timed out"))?
            .map_err(io::Error::other)?;
        let (gone, rss_bytes) = status(&result, self.app)?;
        if gone {
            return Ok(Sample {
                t_ms,
                gone,
                ..Sample::default()
            });
        }
        let mut sample = Sample {
            t_ms,
            rss_bytes,
            ..Sample::default()
        };
        if let Some(disk) = &self.disk {
            if self
                .disk_at
                .is_none_or(|last| t_ms.saturating_sub(last) >= DISK_PERIOD_MS)
            {
                self.disk_at = Some(t_ms);
                sample.disk_sampled = true;
                sample.disk_bytes = disk.size(self.deadline);
            }
        }
        if let Some(probe) = &self.probe {
            sample.probe_ms = probe.run(&self.cwd, self.deadline)?;
        }
        Ok(sample)
    }
}

struct Probe {
    argv: Vec<OsString>,
    env: Env,
    caps: Caps,
}

impl Probe {
    fn new(watch: &Watch<'_>, cwd: &Path, state: &Path) -> io::Result<Option<Self>> {
        let Some((program, args)) = watch.probe.split_first() else {
            return Ok(None);
        };
        let program = exec::resolve(program, cwd).map_err(|error| usage(&error))?;
        let argv = std::iter::once(program.into_os_string())
            .chain(args.iter().map(OsString::from))
            .collect();
        let work = state.join("soak");
        private_dir(&work)?;
        let home = work.join("probe-home");
        let tmp = work.join("probe-tmp");
        private_dir(&home)?;
        private_dir(&tmp)?;
        let env = Env::clean(&BTreeMap::new(), &home, &tmp).map_err(|error| usage(&error))?;
        let caps =
            Caps::new(Some(watch.probe_timeout.as_secs()), None).map_err(|error| usage(&error))?;
        Ok(Some(Self { argv, env, caps }))
    }

    fn run(&self, cwd: &Path, deadline: Instant) -> io::Result<Option<u64>> {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let sink = OpenOptions::new().write(true).open("/dev/null")?;
        let result = exec::run_row_with_stop(
            &self.argv,
            cwd,
            &self.env,
            &self.caps,
            &sink,
            |_| Ok(()),
            || Ok(Instant::now() >= deadline),
        )?;
        Ok((result.ended == Ended::Exited(0)).then_some(result.elapsed.as_millis() as u64))
    }
}
