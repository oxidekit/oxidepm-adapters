use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::os::fd::AsFd;
use std::path::Path;

use chrono::{DateTime, TimeDelta, Utc};
use rustix::fs::{open, openat, Dir, FileType, Mode, OFlags};

const MAX_BYTES: usize = 64 * 1024;
const MAX_AGE: TimeDelta = TimeDelta::minutes(15);

pub const UNAVAILABLE: &str = "\
Btrfs helper output is not available.
Generate the candidate with oxidepm guard space --sudoers --user NAME.
See Optional sudo rule in the Guard README, then run guard-btrfs-chunks outside Guard.
";

pub fn read(state: &Path, now: DateTime<Utc>, mut show: impl FnMut(String, String)) {
    let Ok(directory) = open(
        state.join("chunks"),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return;
    };
    let Ok(entries) = Dir::read_from(&directory) else {
        return;
    };

    let names: BTreeSet<_> = entries
        .flatten()
        .filter(|entry| {
            entry.file_type() == FileType::RegularFile || entry.file_type() == FileType::Unknown
        })
        .filter_map(|entry| {
            let name = entry.file_name().to_str().ok()?;
            let stem = name.strip_suffix(".txt")?;
            if stem.is_empty()
                || !stem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return None;
            }
            Some(name.to_owned())
        })
        .collect();
    for name in names {
        if let Some(report) = read_one(&directory, &name, now) {
            show(name, report);
        }
    }
}

fn read_one(directory: impl AsFd, name: &str, now: DateTime<Utc>) -> Option<String> {
    let fd = openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = File::from(fd);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let (header, _) = text.split_once('\n')?;
    let (generated, _) = header.strip_prefix("generated=")?.split_once(" command=")?;
    let time = DateTime::parse_from_rfc3339(generated).ok()?;
    let age = now.signed_duration_since(time);
    if age < TimeDelta::zero() || age > MAX_AGE {
        return None;
    }
    let mut clean: String = text
        .chars()
        .filter(|ch| *ch == '\n' || !ch.is_control())
        .collect();
    clean.truncate(clean.floor_char_boundary(MAX_BYTES));
    Some(clean)
}
