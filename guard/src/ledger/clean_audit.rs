use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::OFlags;
use serde::Serialize;

use super::clean::{ItemReport, Outcome};
use super::plan::open_absolute;

const FILE: &str = "clean-audit.jsonl";
const OLD_FILE: &str = "clean-audit.jsonl.1";
const ROTATE_BYTES: u64 = 5 * 1024 * 1024;

pub(super) struct Audit<'a> {
    dir: &'a Path,
    path: PathBuf,
    plan_id: &'a str,
    file: File,
    bytes: u64,
}

#[derive(Serialize)]
struct Entry<'a> {
    plan_id: &'a str,
    lane: &'a str,
    #[serde(with = "super::cache::path_value")]
    path: &'a Path,
    outcome: Outcome,
    free_before: Option<u64>,
    free_after: Option<u64>,
    freed_bytes: Option<u64>,
    expected_bytes: u64,
    reclaimed_less_than_expected: bool,
    skipped_mounts: bool,
    entry_errors: bool,
}

impl<'a> Audit<'a> {
    pub(super) fn open(dir: &'a Path, plan_id: &'a str) -> io::Result<Self> {
        open_absolute(dir, OFlags::PATH)?;
        let path = dir.join(FILE);
        let (file, bytes) = open_log(dir, &path)?;
        File::open(dir)?.sync_all()?;
        Ok(Self {
            dir,
            path,
            plan_id,
            file,
            bytes,
        })
    }

    pub(super) fn append(&mut self, item: &ItemReport) -> io::Result<()> {
        let mut line = serde_json::to_vec(&Entry {
            plan_id: self.plan_id,
            lane: &item.lane,
            path: &item.path,
            outcome: item.outcome,
            free_before: item.free_before,
            free_after: item.free_after,
            freed_bytes: item.freed_bytes,
            expected_bytes: item.expected_bytes,
            reclaimed_less_than_expected: item.reclaimed_less_than_expected,
            skipped_mounts: !item.skipped_mounts.is_empty(),
            entry_errors: !item.failures.is_empty(),
        })?;
        line.push(b'\n');
        if self.bytes + line.len() as u64 > ROTATE_BYTES {
            fs::rename(&self.path, self.dir.join(OLD_FILE))?;
            (self.file, self.bytes) = open_log(self.dir, &self.path)?;
            File::open(self.dir)?.sync_all()?;
        }
        self.file.write_all(&line)?;
        self.file.sync_data()?;
        self.bytes += line.len() as u64;
        Ok(())
    }
}

fn open_log(dir: &Path, path: &Path) -> io::Result<(File, u64)> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != fs::metadata(dir)?.uid()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(io::Error::other(
            "cleanup audit needs a private regular file",
        ));
    }
    Ok((file, metadata.len()))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn rotation_keeps_one_previous_audit_file() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path();
        let target = dir.join(FILE);
        let previous = dir.join(OLD_FILE);
        fs::write(&previous, b"older audit").unwrap();
        let padded = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&target)
            .unwrap();
        padded.set_len(ROTATE_BYTES).unwrap();
        let item = ItemReport {
            lane: "build".into(),
            path: dir.join("build"),
            outcome: Outcome::Removed,
            free_before: Some(1024),
            free_after: Some(2048),
            freed_bytes: Some(1024),
            expected_bytes: 4096,
            reclaimed_less_than_expected: true,
            failures: vec![],
            skipped_mounts: vec![],
        };

        let mut audit = Audit::open(dir, "example").unwrap();
        audit.append(&item).unwrap();
        audit.append(&item).unwrap();

        assert_eq!(fs::metadata(previous).unwrap().len(), ROTATE_BYTES);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
        let written = fs::read_to_string(target).unwrap();
        assert_eq!(written.lines().count(), 2);
        for line in written.lines() {
            let row: Value = serde_json::from_str(line).unwrap();
            assert_eq!(row["plan_id"], "example");
            assert_eq!(row["outcome"], "removed");
            assert_eq!(row["free_before"], 1024);
            assert_eq!(row["reclaimed_less_than_expected"], true);
        }
    }
}
