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
Generate the rule with oxidepm guard space --sudoers --user NAME.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn try_at(secs: i64, nanos: u32) -> Option<DateTime<Utc>> {
        DateTime::from_timestamp(secs, nanos)
    }

    #[test]
    fn chunk_generated_header_reads_with_the_strict_rfc3339_profile() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = dir.path().join("chunks");
        fs::create_dir(&chunks).unwrap();
        let file = chunks.join("root.txt");
        let fixed_now = try_at(1_796_906_096, 0).unwrap();

        let accepts_at = |text: &str, now: DateTime<Utc>| -> bool {
            fs::write(&file, format!("generated={text} command=btrfs\nok\n")).unwrap();
            let mut seen = false;
            read(dir.path(), now, |_, _| seen = true);
            seen
        };

        for &(text, strict, _) in cases::TIMESTAMP_CASES {
            let now = strict
                .and_then(|(s, n)| try_at(s, n))
                .unwrap_or(fixed_now);
            assert_eq!(accepts_at(text, now), strict.is_some(), "case {text:?}");
        }
        for &(text, strict, _) in cases::LEAP_SECOND_CASES {
            let now = strict
                .and_then(|(s, _)| try_at(s + 2, 0))
                .unwrap_or(fixed_now);
            assert_eq!(accepts_at(text, now), strict.is_some(), "leap {text:?}");
        }
        for &(text, strict, _) in cases::FAR_CASES {
            let now = strict
                .and_then(|(s, n)| try_at(s, n))
                .unwrap_or(fixed_now);
            if accepts_at(text, now) {
                assert!(strict.is_some(), "far {text:?}");
            }
        }
    }
}
