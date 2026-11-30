use std::io;
use std::path::Path;

use super::{clean, Observation};
use crate::config::{Rule, Rules};
use crate::delta::{Engine, Policy, Reading, Sample, Severity, Subject};
use crate::probes::{sample_id, HostProbes};

pub fn observe(
    probes: &impl HostProbes,
    rules: &Rules,
    engine: &mut Engine,
    now: u64,
    policy: Policy,
) {
    observe_pressure("load", &rules.load, 400, || probes.load_hundredths(), now)
        .apply(engine, now, policy);
    observe_pressure("swap", &rules.swap, 80, || probes.swap_percent(), now)
        .apply(engine, now, policy);

    let removed: Vec<_> = engine.items()
        .map(|(item, _)| &item.key)
        .filter(|key| {
            key.kind == "disk"
                && matches!(&key.subject, Subject::Host(path) if !rules.disk.mounts.contains_key(path))
        })
        .cloned()
        .collect();
    for key in removed {
        engine.observe(key, None, now, policy);
    }

    for (path, mount) in &rules.disk.mounts {
        let reading =
            (rules.disk.enabled && mount.enabled()).then(|| probes.available_mib(Path::new(path)));
        let floor = mount.threshold(rules.disk.threshold);
        observation("disk", path, reading, now, |available| {
            let deficit = floor.checked_sub(available).filter(|&value| value > 0)?;
            Some((deficit, Some(format!("{available} MiB available"))))
        })
        .apply(engine, now, policy);
    }
}

fn observe_pressure(
    kind: &str,
    rule: &Rule,
    default: u64,
    read: impl FnOnce() -> io::Result<u64>,
    now: u64,
) -> Observation {
    let reading = rule.enabled_by_default(false).then(read);
    observation(kind, "host", reading, now, |value| {
        (value >= rule.threshold(default)).then_some((value, None))
    })
}

fn observation(
    kind: &str,
    subject: &str,
    reading: Option<io::Result<u64>>,
    now: u64,
    violation: impl FnOnce(u64) -> Option<(u64, Option<String>)>,
) -> Observation {
    let sample = reading.and_then(|reading| {
        let (value, detail) = match reading {
            Ok(value) => {
                let (value, detail) = violation(value)?;
                (Reading::Value(value), detail)
            }
            Err(error) => (Reading::Unknown, Some(format!("{:?}", error.kind()))),
        };
        Some(Sample {
            label: clean(subject),
            severity: Severity::Warning,
            value,
            evidence_ids: vec![sample_id(kind, now, subject)],
            detail,
        })
    });
    Observation::host(kind, subject, sample)
}
