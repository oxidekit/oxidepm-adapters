//! Shared encoding, verification and append recovery for ledger journals.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

use rustix::fs::OFlags;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::files::{invalid, open_private, remove_if_present, sync_dir, write_atomic, PrivateDir};
use crate::row::MAX_ROW_BYTES;

pub const MAX_LINE_BYTES: usize = 2 * MAX_ROW_BYTES + 1024;
pub const MAX_ROAD_LINE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Record<T> {
    pub entry: T,
    pub sha256: String,
}

impl<T: Serialize> Record<T> {
    pub fn new(entry: T) -> io::Result<Self> {
        let sha256 = hash(&serde_json::to_vec(&entry)?);
        Ok(Self { entry, sha256 })
    }

    pub fn line(&self) -> io::Result<Vec<u8>> {
        let mut line = serde_json::to_vec(self)?;
        line.push(b'\n');
        Ok(line)
    }
}

impl<T: DeserializeOwned + Serialize> Record<T> {
    pub(crate) fn decode(line: &[u8]) -> io::Result<Self> {
        let record: Self = serde_json::from_slice(line)?;
        if record.line()? != line || record.sha256 != hash(&serde_json::to_vec(&record.entry)?) {
            return Err(invalid("record checksum or encoding mismatch"));
        }
        Ok(record)
    }
}

pub struct Journal<'a> {
    dir: Directory<'a>,
    file: &'static str,
    pending: &'static str,
    label: &'static str,
    max_line_bytes: usize,
}

enum Directory<'a> {
    Path(&'a Path),
    Open(&'a PrivateDir),
}

impl<'a> Journal<'a> {
    pub fn path(
        dir: &'a Path,
        file: &'static str,
        pending: &'static str,
        label: &'static str,
    ) -> Self {
        Self {
            dir: Directory::Path(dir),
            file,
            pending,
            label,
            max_line_bytes: MAX_LINE_BYTES,
        }
    }

    pub fn with_max_line_bytes(mut self, max_line_bytes: usize) -> Self {
        self.max_line_bytes = max_line_bytes;
        self
    }

    pub fn check_line_size(&self, line: &[u8]) -> io::Result<()> {
        if line.len() > self.max_line_bytes {
            return Err(invalid(format!("{} record too large", self.label)));
        }
        Ok(())
    }

    pub fn at(
        dir: &'a PrivateDir,
        file: &'static str,
        pending: &'static str,
        label: &'static str,
        max_line_bytes: usize,
    ) -> Self {
        Self {
            dir: Directory::Open(dir),
            file,
            pending,
            label,
            max_line_bytes,
        }
    }

    pub fn replay<T: DeserializeOwned + Serialize>(
        &self,
        recover: bool,
        mut apply: impl FnMut(Record<T>, &[u8]) -> io::Result<()>,
    ) -> io::Result<Vec<u8>> {
        let mut suffix = Vec::new();
        if let Some(file) = self.open_read(self.file)? {
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            for number in 1.. {
                line.clear();
                if reader
                    .by_ref()
                    .take((self.max_line_bytes + 1) as u64)
                    .read_until(b'\n', &mut line)?
                    == 0
                {
                    break;
                }
                if line.len() > self.max_line_bytes {
                    return Err(self.bad_line(number, "record too large"));
                }
                if !line.ends_with(b"\n") {
                    let pending = self
                        .read_pending(&line, recover)?
                        .ok_or_else(|| self.bad_line(number, "incomplete record"))?;
                    suffix.extend_from_slice(&pending[line.len()..]);
                    line = pending;
                }
                let record = Record::decode(&line).map_err(|error| self.bad_line(number, error))?;
                apply(record, &line).map_err(|error| self.bad_line(number, error))?;
            }
        }
        Ok(suffix)
    }

    pub fn stage_and_append(&self, line: &[u8]) -> io::Result<()> {
        self.check_line_size(line)?;
        match self.dir {
            Directory::Path(dir) => write_atomic(dir, self.pending, line)?,
            Directory::Open(dir) => dir.write_atomic(self.pending, line)?,
        }
        self.append(line)
    }

    pub fn clear_stage(&self) -> io::Result<()> {
        match self.dir {
            Directory::Path(dir) => remove_if_present(&dir.join(self.pending)),
            Directory::Open(dir) => {
                dir.remove_if_present(self.pending)?;
                dir.sync()
            }
        }
    }

    pub fn append(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let file = match self.dir {
            Directory::Path(dir) => open_private(
                &dir.join(self.file),
                OpenOptions::new().append(true).create(true),
            )?,
            Directory::Open(dir) => {
                dir.file(self.file, OFlags::WRONLY | OFlags::APPEND | OFlags::CREATE)?
            }
        };
        let mut file = file.ok_or_else(|| invalid("ledger directory was removed"))?;
        file.write_all(bytes)?;
        file.sync_data()?;
        match self.dir {
            Directory::Path(dir) => sync_dir(dir),
            Directory::Open(dir) => dir.sync(),
        }
    }

    pub fn bad_line(
        &self,
        number: impl std::fmt::Display,
        detail: impl std::fmt::Display,
    ) -> io::Error {
        invalid(format!("{} line {number}: {detail}", self.label))
    }

    fn open_read(&self, name: &str) -> io::Result<Option<File>> {
        match self.dir {
            Directory::Path(dir) => open_private(&dir.join(name), OpenOptions::new().read(true)),
            Directory::Open(dir) => dir.file(name, OFlags::RDONLY),
        }
    }

    pub fn pending_line(&self) -> io::Result<Option<Vec<u8>>> {
        let Some(file) = self.open_read(self.pending)? else {
            return Ok(None);
        };
        let mut pending = Vec::new();
        file.take((self.max_line_bytes + 1) as u64)
            .read_to_end(&mut pending)?;
        Ok(Some(pending))
    }

    fn read_pending(&self, prefix: &[u8], recover: bool) -> io::Result<Option<Vec<u8>>> {
        if !recover {
            return Ok(None);
        }
        Ok(self.pending_line()?.filter(|pending| {
            pending.len() <= self.max_line_bytes
                && pending.ends_with(b"\n")
                && pending.starts_with(prefix)
        }))
    }
}

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_and_append_refuses_lines_exceeding_cap_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::path(dir.path(), "history.jsonl", "history.pending", "history")
            .with_max_line_bytes(16);
        let err = journal.stage_and_append(&vec![b'x'; 17]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!dir.path().join("history.jsonl").exists());
        assert!(!dir.path().join("history.pending").exists());
    }
}
