use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use chrono::{DateTime, Utc};
use oxidepm_adapter_kit::state::StateDir;
use oxidepm_core::approval::valid_id;
use rustix::fs::{open, openat, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};

const MAX_RECORD: usize = 2 * oxidepm_adapter_relay::HARD_CAP + 1024;
pub const MAX_PENDING: usize = 32;
const MAX_OUTBOX_LIST: usize = 256;
const OPEN_READ: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pending {
    pub target: String,
    pub endpoint: String,
    pub recipient: String,
    pub peer: String,
    pub text: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Serialize)]
pub struct OutboxEntry {
    name: String,
    bytes: u64,
}

pub struct State {
    root_fd: OwnedFd,
    pending: StateDir,
    pending_fd: OwnedFd,
    outbox_fd: OwnedFd,
    uid: u32,
}

impl State {
    pub fn open(path: &Path) -> io::Result<Self> {
        StateDir::open(path)?;
        let root_fd = open(path, OPEN_READ | OFlags::DIRECTORY, Mode::empty())?;
        let uid = File::from(root_fd.try_clone()?).metadata()?.uid();
        let pending_path = path.join("pending");
        let pending = StateDir::open(&pending_path)?;
        let pending_fd = openat(
            &root_fd,
            "pending",
            OPEN_READ | OFlags::DIRECTORY,
            Mode::empty(),
        )?;
        StateDir::open(path.join("outbox"))?;
        let outbox_fd = openat(
            &root_fd,
            "outbox",
            OPEN_READ | OFlags::DIRECTORY,
            Mode::empty(),
        )?;
        // A process killed during an atomic write may have left the temporary file behind.
        for entry in Dir::read_from(&pending_fd)? {
            let entry = entry?;
            if entry.file_name().to_bytes().starts_with(b".apr_")
                && entry.file_name().to_bytes().ends_with(b".tmp")
            {
                unlinkat(&pending_fd, entry.file_name(), AtFlags::empty())?;
            }
        }
        Ok(Self {
            root_fd,
            pending,
            pending_fd,
            outbox_fd,
            uid,
        })
    }

    pub fn config(&self) -> io::Result<Vec<u8>> {
        read_regular(&self.root_fd, "config.toml", self.uid, 16 * 1024, false)
    }

    pub fn pending_ids(&self) -> io::Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in Dir::read_from(&self.pending_fd)? {
            let entry = entry?;
            if let Ok(name) = entry.file_name().to_str() {
                if valid_id(name) {
                    ids.push(name.to_owned());
                }
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    pub fn write_pending(&self, id: &str, pending: &Pending) -> io::Result<()> {
        debug_assert!(valid_id(id));
        self.pending
            .write_private(id, &serde_json::to_vec(pending)?)
    }

    pub fn pending(&self, id: &str) -> io::Result<Pending> {
        debug_assert!(valid_id(id));
        let bytes = read_regular(&self.pending_fd, id, self.uid, MAX_RECORD, true)?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }

    pub fn remove_pending(&self, id: &str) -> io::Result<()> {
        debug_assert!(valid_id(id));
        match unlinkat(&self.pending_fd, id, AtFlags::empty()) {
            Ok(()) => Ok(rustix::fs::fsync(&self.pending_fd)?),
            Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn read_outbox(&self, name: &str, cap: usize) -> io::Result<Vec<u8>> {
        if !valid_outbox_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid outbox name",
            ));
        }
        read_regular(
            &self.outbox_fd,
            &format!("{name}.txt"),
            self.uid,
            cap,
            false,
        )
    }

    pub fn list_outbox(&self) -> io::Result<(Vec<OutboxEntry>, bool)> {
        let mut files = Vec::new();
        for entry in Dir::read_from(&self.outbox_fd)? {
            let entry = entry?;
            let Some(name) = entry
                .file_name()
                .to_str()
                .ok()
                .and_then(|name| name.strip_suffix(".txt"))
                .filter(|name| valid_outbox_name(name))
            else {
                continue;
            };
            let stat = match statat(
                &self.outbox_fd,
                entry.file_name(),
                AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Ok(stat) => stat,
                Err(rustix::io::Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                && stat.st_uid == self.uid
                && stat.st_nlink == 1
            {
                if files.len() == MAX_OUTBOX_LIST {
                    files.sort_unstable_by(|a: &OutboxEntry, b| a.name.cmp(&b.name));
                    return Ok((files, true));
                }
                files.push(OutboxEntry {
                    name: format!("{name}.txt"),
                    bytes: stat.st_size as u64,
                });
            }
        }
        files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok((files, false))
    }

    pub fn open_log(&self) -> io::Result<File> {
        let fd = openat(
            &self.root_fd,
            "log.jsonl",
            OFlags::WRONLY
                | OFlags::CLOEXEC
                | OFlags::CREATE
                | OFlags::APPEND
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?;
        let file = File::from(fd);
        check_file(&file, self.uid, true)?;
        Ok(file)
    }
}

pub fn append_log(mut file: &File, row: &serde_json::Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(row)?;
    line.push(b'\n');
    file.write_all(&line)?;
    file.sync_data()
}

fn valid_outbox_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn check_file(file: &File, uid: u32, private: bool) -> io::Result<u64> {
    let stat = file.metadata()?;
    let forbidden_mode = if private { 0o077 } else { 0o022 };
    if !stat.is_file()
        || stat.uid() != uid
        || stat.nlink() != 1
        || stat.mode() & forbidden_mode != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "invalid relay file",
        ));
    }
    Ok(stat.len())
}

fn read_regular(
    dir: impl AsFd,
    name: &str,
    uid: u32,
    cap: usize,
    private: bool,
) -> io::Result<Vec<u8>> {
    let file = File::from(openat(dir, name, OPEN_READ, Mode::empty())?);
    if check_file(&file, uid, private)? > cap as u64 {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "relay file exceeds its byte limit",
        ));
    }
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "relay file exceeds its byte limit",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn at(secs: i64, nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, nanos).unwrap()
    }

    fn parts(time: DateTime<Utc>) -> (i64, u32) {
        (time.timestamp(), time.timestamp_subsec_nanos())
    }

    #[test]
    fn pending_expires_at_pins_auto_si_z_and_relaxed_parse() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        for ((secs, nanos), want) in [
            ((BASE, 0), "2026-12-10T12:34:56Z"),
            ((BASE, 120_000_000), "2026-12-10T12:34:56.120Z"),
            ((BASE, 123_400_000), "2026-12-10T12:34:56.123400Z"),
            ((BASE, 123_456_780), "2026-12-10T12:34:56.123456780Z"),
            ((BASE, 123_456_789), "2026-12-10T12:34:56.123456789Z"),
            ((0, 0), "1970-01-01T00:00:00Z"),
        ] {
            let pending = Pending {
                target: "%1".into(),
                endpoint: "/tmp/tmux".into(),
                recipient: "pane".into(),
                peer: "peer".into(),
                text: "hello".into(),
                expires_at: at(secs, nanos),
            };
            let val = serde_json::to_value(&pending).unwrap();
            assert_eq!(val["expires_at"], want, "nanos={nanos}");
        }

        cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
            let raw = serde_json::json!({
                "target": "%1",
                "endpoint": "/tmp/tmux",
                "recipient": "pane",
                "peer": "peer",
                "text": "hello",
                "expires_at": text,
            });
            serde_json::from_value::<Pending>(raw)
                .ok()
                .map(|p| parts(p.expires_at))
        });
    }
}
