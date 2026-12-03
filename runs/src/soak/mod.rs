//! Time-sliced sampling and stored measurements.

mod alarms;
mod disk;
mod slice;
mod source;
mod store;
mod trend;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use oxidepm_adapter_proto::messages::InvokeParams;
use oxidepm_adapter_sdk::Host;
use serde_json::json;
use tokio::runtime::Handle;

use crate::record::now_ms;
use crate::skeleton::valid_campaign;
use crate::verbs::{usage, Reply};

const WATCH: &str = "watch NAME --app APP [--slice SECS] [--interval SECS] [--disk-dir DIR] [--probe-timeout SECS] [--window MINUTES] [--rss-mib-per-hour N] [--disk-mib-per-hour N] [--probe-ms-per-hour N] [--max-rss-mib N] [--max-disk-mib N] [-- PROBE ARGV...]";
const USAGE: &str = "usage: runs-soak watch NAME --app APP [OPTIONS] [-- PROBE ARGV...] | show NAME [--after SEQ] | series NAME [--last N]";

struct Watch<'a> {
    app: &'a str,
    disk_dir: Option<&'a str>,
    probe: &'a [String],
    slice: Duration,
    interval: Duration,
    probe_timeout: Duration,
    window: Duration,
    rss_per_hour: f64,
    disk_per_hour: f64,
    probe_per_hour: f64,
    max_rss: Option<f64>,
    max_disk: Option<f64>,
}

impl<'a> Watch<'a> {
    fn parse(args: &'a [String]) -> io::Result<Self> {
        let (options, probe) = match args.iter().position(|arg| arg == "--") {
            Some(at) if at + 1 < args.len() => (&args[..at], &args[at + 1..]),
            Some(_) => return Err(usage("-- must be followed by a probe command")),
            None => (args, &[][..]),
        };
        if probe.iter().any(|arg| arg.contains('\0')) {
            return Err(usage("probe arguments cannot contain NUL"));
        }
        let mut options = Options::parse(options)?;
        let app = options
            .take("--app")
            .filter(|app| !app.is_empty() && !app.chars().any(char::is_control))
            .ok_or_else(|| usage("watch requires --app APP"))?;
        let disk_dir = options.take("--disk-dir");
        let slice = options.whole("--slice", 3000, 1, 3300)?;
        let interval = options.whole("--interval", 30, 1, 3300)?;
        let probe_timeout = options.whole("--probe-timeout", 5, 1, 300)?;
        let window = options.whole("--window", 60, 1, 360)?;
        let settings = Self {
            app,
            disk_dir,
            probe,
            slice: Duration::from_secs(slice),
            interval: Duration::from_secs(interval),
            probe_timeout: Duration::from_secs(probe_timeout),
            window: Duration::from_secs(window * 60),
            rss_per_hour: options.positive("--rss-mib-per-hour")?.unwrap_or(10.0),
            disk_per_hour: options.positive("--disk-mib-per-hour")?.unwrap_or(50.0),
            probe_per_hour: options.positive("--probe-ms-per-hour")?.unwrap_or(50.0),
            max_rss: options.positive("--max-rss-mib")?,
            max_disk: options.positive("--max-disk-mib")?,
        };
        options.finish()?;
        Ok(settings)
    }

    fn plan(&self, name: &str) -> Reply {
        let mut samples = vec!["rss"];
        if self.disk_dir.is_some() {
            samples.push("disk");
        }
        if !self.probe.is_empty() {
            samples.push("probe");
        }
        Reply {
            text: format!(
                "dry run: would sample {} for {name} every {} seconds for up to {} seconds\n",
                samples.join(", "),
                self.interval.as_secs(),
                self.slice.as_secs(),
            ),
            exit_code: 0,
            data: json!({
                "dry_run": true,
                "name": name,
                "app": self.app,
                "samples": samples,
                "slice_secs": self.slice.as_secs(),
                "interval_secs": self.interval.as_secs(),
                "disk_dir": self.disk_dir,
                "probe": self.probe,
                "probe_timeout_secs": self.probe_timeout.as_secs(),
                "window_minutes": self.window.as_secs() / 60,
                "rss_mib_per_hour": self.rss_per_hour,
                "disk_mib_per_hour": self.disk_per_hour,
                "probe_ms_per_hour": self.probe_per_hour,
                "max_rss_mib": self.max_rss,
                "max_disk_mib": self.max_disk,
            }),
        }
    }
}

struct Options<'a>(BTreeMap<&'a str, &'a str>);

impl<'a> Options<'a> {
    fn parse(args: &'a [String]) -> io::Result<Self> {
        let mut values = BTreeMap::new();
        for pair in args.chunks(2) {
            let [flag, value] = pair else {
                return Err(usage(&format!("{} needs a value", pair[0])));
            };
            if !flag.starts_with("--") || value.starts_with("--") {
                return Err(usage(USAGE));
            }
            if values.insert(flag.as_str(), value.as_str()).is_some() {
                return Err(usage(&format!("{flag} was given twice")));
            }
        }
        Ok(Self(values))
    }

    fn take(&mut self, flag: &str) -> Option<&'a str> {
        self.0.remove(flag)
    }

    fn finish(self) -> io::Result<()> {
        if let Some((flag, _)) = self.0.first_key_value() {
            return Err(usage(&format!("unknown option {flag}")));
        }
        Ok(())
    }

    fn whole(&mut self, flag: &str, default: u64, min: u64, max: u64) -> io::Result<u64> {
        match self.take(flag) {
            None => Ok(default),
            Some(value) => value
                .parse()
                .ok()
                .filter(|value| (min..=max).contains(value))
                .ok_or_else(|| {
                    usage(&format!(
                        "{flag} must be a whole number from {min} to {max}"
                    ))
                }),
        }
    }

    fn positive(&mut self, flag: &str) -> io::Result<Option<f64>> {
        self.take(flag)
            .map(|value| {
                value
                    .parse()
                    .ok()
                    .filter(|value: &f64| value.is_finite() && *value > 0.0)
                    .ok_or_else(|| usage(&format!("{flag} must be a positive number")))
            })
            .transpose()
    }
}

pub(crate) fn invoke(state: &Path, call: &InvokeParams, host: Option<&Host>) -> io::Result<Reply> {
    if call.argv == ["watch", "--help"] {
        return Ok(Reply {
            text: format!("usage: runs-soak {WATCH}\n"),
            exit_code: 0,
            data: json!({}),
        });
    }
    let [sub, name, args @ ..] = call.argv.as_slice() else {
        return Err(usage(USAGE));
    };
    if !valid_campaign(name) {
        return Err(usage("not a soak name"));
    }
    match sub.as_str() {
        "watch" => {
            let watch = Watch::parse(args)?;
            if call.dry_run {
                return Ok(watch.plan(name));
            }
            let host = host.ok_or_else(|| usage("watch requires the daemon"))?;
            run_watch(state, name, Path::new(&call.cwd), &watch, host)
        }
        "show" => show(state, name, args),
        "series" => series(state, name, args),
        _ => Err(usage(USAGE)),
    }
}

fn run_watch(
    state: &Path,
    name: &str,
    cwd: &Path,
    watch: &Watch<'_>,
    host: &Host,
) -> io::Result<Reply> {
    let mut store = store::Store::open(state, name, now_ms())?;
    let deadline = Instant::now() + watch.slice;
    let mut source = source::SnapshotSource::new(
        host,
        watch,
        cwd,
        state,
        deadline,
        store.series.last_disk_at(),
    )?;
    let mut samples = 0;
    let mut last = None;
    let mut fits = BTreeMap::new();
    let mut alarms = Vec::new();
    let mut alarms_file = alarms::read(state, name)?;
    let mut audit_note_errors = 0;
    let ended = slice::run(&mut source, watch.interval, deadline, |sample| {
        store.series.add_sample(sample)?;
        samples += 1;
        last = store.series.rows().next_back().cloned();
        let sample = &last.as_ref().expect("just stored a sample").sample;
        let new_alarms = if sample.gone {
            vec![alarms_file.gone(sample.t_ms)?]
        } else {
            let evaluation = trend::Evaluation::new(
                watch,
                store.series.rows().map(|point| &point.sample),
                sample,
            );
            fits = evaluation.fits;
            let mut new_alarms = Vec::new();
            for hit in evaluation.alarms {
                if let Some(alarm) = alarms_file.alarm(sample.t_ms, hit)? {
                    new_alarms.push(alarm);
                    if new_alarms.len() + alarms.len() == MAX_SLICE_ALARMS {
                        break;
                    }
                }
            }
            new_alarms
        };
        for alarm in new_alarms {
            if !audit(host, alarm.note(name)) {
                audit_note_errors += 1;
            }
            alarms.push(alarm);
        }
        if alarms.len() == MAX_SLICE_ALARMS && !sample.gone {
            return Ok(Some(slice::End::AlarmLimit));
        }
        Ok(None)
    })?;
    let mut text = format!("soak {name}: {samples} samples\n");
    for alarm in &alarms {
        let _ = writeln!(text, "{}", alarm.note(name));
    }
    Ok(Reply {
        text,
        exit_code: 0,
        data: json!({
            "samples_taken": samples,
            "last_sample": last,
            "slice_ended": ended,
            "fits": fits,
            "alarms": alarms,
            "audit_note_errors": audit_note_errors,
        }),
    })
}

fn series(state: &Path, name: &str, args: &[String]) -> io::Result<Reply> {
    let mut options = Options::parse(args)?;
    let last = options.whole("--last", 50, 1, 300)? as usize;
    options.finish()?;

    let log = store::read_series(state, name)?;
    let samples: Vec<_> = log
        .rows()
        .skip(log.rows().len().saturating_sub(last))
        .collect();
    let mut text = String::new();
    for sample in &samples {
        text.push_str(&serde_json::to_string(sample)?);
        text.push('\n');
    }
    if text.is_empty() {
        text.push_str("no samples\n");
    }
    Ok(Reply {
        text,
        exit_code: 0,
        data: json!({"samples": samples}),
    })
}

fn show(state: &Path, name: &str, args: &[String]) -> io::Result<Reply> {
    let mut options = Options::parse(args)?;
    let after = options.whole("--after", 0, 0, u64::MAX)?;
    options.finish()?;

    let log = alarms::read(state, name)?;
    let alarms: Vec<_> = log.rows().filter(|alarm| alarm.seq > after).collect();
    let mut text = String::new();
    for alarm in &alarms {
        let _ = writeln!(text, "{} {} {}", alarm.seq, alarm.t_ms, alarm.code);
    }
    if text.is_empty() {
        text.push_str("no alarms\n");
    }
    Ok(Reply {
        text,
        exit_code: 0,
        data: json!({"alarms": alarms}),
    })
}

const MAX_SLICE_ALARMS: usize = 5;

fn audit(host: &Host, note: String) -> bool {
    Handle::current().block_on(async {
        tokio::time::timeout(Duration::from_secs(2), host.audit_note(note))
            .await
            .is_ok_and(|reply| reply.is_ok())
    })
}
